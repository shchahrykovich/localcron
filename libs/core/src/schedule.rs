//! When a job runs.
//!
//! Five forms:
//! - A cron expression with five fields, `minute hour day-of-month month
//!   day-of-week`, in the Mac's local time: `0 9 * * wed` is every Wednesday
//!   at 09:00. Names (`jan`, `wed`), lists (`1,15`), ranges (`mon-fri`) and
//!   steps (`*/15`) work. `@hourly`, `@daily`, `@weekly`, `@monthly` and
//!   `@yearly` are short forms.
//! - `@at 2026-11-05 09:00`: once, at that local time.
//! - `@in 20m`: once, that long from now. `resolve` turns it into `@at`
//!   when the job is saved, so the time does not move on each restart.
//! - `@always`: a monitor, with no times. The daemon keeps it running
//!   (`monitor`).
//! - `@random 4/day gap 3h`: so many runs a day at random times. It has no
//!   list of times: the daemon chooses the next one when a run ends
//!   (`Random::pick`).
//!
//! Day-of-month and day-of-week follow classic cron: when both are restricted
//! (neither starts with `*`), a day matches if either one matches.

use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ScheduleError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Schedule {
    Cron(Cron),
    /// Once, at this local time.
    At(NaiveDateTime),
    /// `@always`: a monitor. It has no times; the daemon starts it and
    /// starts it again when its run ends (`monitor::Restart`).
    Always,
    /// `@random 4/day gap 3h`: the daemon chooses each time when the run
    /// before it ended (`Random::pick`).
    Random(Random),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u32,
    days: u32,
    months: u16,
    weekdays: u8,
    day_star: bool,
    weekday_star: bool,
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const WEEKDAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTH_NAMES: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// How far `next_after` looks ahead. `0 0 29 2 *` (29 February) runs within 8 years.
const LOOKAHEAD_DAYS: i64 = 366 * 9;
/// The most runs a day of `@random`.
const MAX_RANDOM_TIMES: u32 = 100;
const DAY_SECS: i64 = 86400;

impl Schedule {
    pub fn parse(text: &str) -> Result<Self, ScheduleError> {
        let text = text.trim();
        if let Some(rest) = text.strip_prefix("@at") {
            return parse_at(rest.trim()).map(Schedule::At);
        }
        if text.eq_ignore_ascii_case("@always") {
            return Ok(Schedule::Always);
        }
        if in_rest(text).is_some() {
            return Err(ScheduleError(format!("{text:?} is a time from now: @in becomes @at when the job is saved")));
        }
        if let Some(rest) = rest_after(text, "@random") {
            return Random::parse(rest).map(Schedule::Random);
        }
        let expanded = match text.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *".to_string(),
            "@monthly" => "0 0 1 * *".to_string(),
            "@weekly" => "0 0 * * 0".to_string(),
            "@daily" | "@midnight" => "0 0 * * *".to_string(),
            "@hourly" => "0 * * * *".to_string(),
            other if other.starts_with('@') => {
                return Err(ScheduleError(format!(
                    "unknown schedule {text:?}: use five cron fields, @hourly, @daily, @weekly, @monthly, @yearly, @at YYYY-MM-DD HH:MM, @in 20m, @random 4/day gap 3h or @always"
                )));
            }
            _ => text.to_string(),
        };
        Cron::parse(&expanded).map(Schedule::Cron)
    }

    /// The first run time strictly after `after`, or None (an `@at` time
    /// that has passed, or a date that never comes, like 31 February). Also
    /// None for `@always` and `@random`, which have no list of times.
    pub fn next_after<Tz: TimeZone>(&self, after: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        match self {
            Schedule::Cron(cron) => cron.next_after(after),
            Schedule::At(at) => earliest(&after.timezone(), at).filter(|t| t > after),
            Schedule::Always | Schedule::Random(_) => None,
        }
    }

    pub fn is_once(&self) -> bool {
        matches!(self, Schedule::At(_))
    }

    pub fn is_always(&self) -> bool {
        matches!(self, Schedule::Always)
    }

    pub fn is_random(&self) -> bool {
        matches!(self, Schedule::Random(_))
    }

    /// Plain English for the menu bar app and for agents to confirm what they
    /// set: "At 09:00 on Wednesday". Falls back to the expression.
    pub fn describe(&self) -> String {
        match self {
            Schedule::At(at) => {
                let time = if at.second() == 0 { at.format("%H:%M") } else { at.format("%H:%M:%S") };
                format!("Once, on {} at {time}", at.format("%a %-d %b %Y"))
            }
            Schedule::Cron(cron) => cron.describe(),
            Schedule::Always => "Always on".to_string(),
            Schedule::Random(random) => random.describe(),
        }
    }
}

fn parse_at(text: &str) -> Result<NaiveDateTime, ScheduleError> {
    let text = text.replace('T', " ");
    for format in ["%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(&text, format) {
            return Ok(t);
        }
    }
    Err(ScheduleError(format!("@at needs a local time like \"@at 2026-11-05 09:00\", not {text:?}")))
}

/// `@in 20m` becomes `@at` that long after `now`, to the second. Every other
/// schedule comes back as it is.
pub fn resolve<Tz: TimeZone>(text: &str, now: &DateTime<Tz>) -> Result<String, ScheduleError> {
    let Some(rest) = in_rest(text.trim()) else { return Ok(text.to_string()) };
    let at = (now.clone() + parse_in(rest)?).naive_local();
    Ok(format!("@at {}", at.format("%Y-%m-%d %H:%M:%S")))
}

/// The text after `@in`, in any case.
fn in_rest(text: &str) -> Option<&str> {
    rest_after(text, "@in")
}

/// The text after `name` at the start of `text`, in any case.
fn rest_after<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.get(..name.len()).filter(|p| p.eq_ignore_ascii_case(name)).map(|_| &text[name.len()..])
}

/// `20m`, `1h30m`, `1h 30m`, `45s`, `2 days`: more than zero, at most
/// `LOOKAHEAD_DAYS`.
fn parse_in(text: &str) -> Result<Duration, ScheduleError> {
    let bad = || ScheduleError(format!("@in needs a time from now like \"@in 20m\", \"@in 1h30m\" or \"@in 45s\", not {:?}", text.trim()));
    let seconds = duration_secs(text).ok_or_else(bad)?;
    if seconds == 0 || seconds > LOOKAHEAD_DAYS * 86400 {
        return Err(bad());
    }
    Ok(Duration::seconds(seconds))
}

/// `20m`, `1h30m`, `1h 30m`, `45s`, `2 days` in seconds. None when the text
/// is not such a time, or is too long to count.
fn duration_secs(text: &str) -> Option<i64> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let mut seconds: i64 = 0;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let n: i64 = rest[..digits].parse().ok()?;
        rest = rest[digits..].trim_start();
        let letters = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
        let unit = match rest[..letters].to_ascii_lowercase().as_str() {
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86400,
            _ => return None,
        };
        rest = rest[letters..].trim_start();
        seconds = n.checked_mul(unit).and_then(|s| seconds.checked_add(s))?;
    }
    Some(seconds)
}

/// "3 hours", "1 hour 30 minutes", "45 seconds".
fn duration_words(secs: i64) -> String {
    let parts = [(secs / 3600, "hour"), (secs % 3600 / 60, "minute"), (secs % 60, "second")];
    let words: Vec<String> =
        parts.iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n} {unit}{}", if *n == 1 { "" } else { "s" })).collect();
    words.join(" ")
}

/// `09:00` as seconds after midnight. `24:00` is the end of the day.
fn clock_secs(text: &str) -> Option<i64> {
    let (h, m) = text.split_once(':')?;
    let digits = |s: &str| (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(h) || !digits(m) {
        return None;
    }
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    (m < 60 && (h < 24 || (h == 24 && m == 0))).then_some(h * 3600 + m * 60)
}

fn clock_text(secs: i64) -> String {
    format!("{:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

/// The local time as an instant. In the autumn hour that happens twice, the
/// first one; in the spring hour that does not exist, None.
fn earliest<Tz: TimeZone>(tz: &Tz, t: &NaiveDateTime) -> Option<DateTime<Tz>> {
    match tz.from_local_datetime(t) {
        LocalResult::Single(t) => Some(t),
        LocalResult::Ambiguous(first, _) => Some(first),
        LocalResult::None => None,
    }
}

/// `@random 4/day gap 3h 09:00-21:00`: so many runs a day, at times chosen
/// one by one (`pick`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Random {
    /// Runs a day, 1 to `MAX_RANDOM_TIMES`.
    times: u32,
    /// The least time from the end of a run to the start of the next one.
    gap_secs: i64,
    /// A run starts from `from_secs` after midnight up to, not at, `to_secs`.
    from_secs: i64,
    to_secs: i64,
}

impl Random {
    /// The words after `@random`, in any order: `4/day`, `gap 3h`,
    /// `09:00-21:00`. Only the runs a day are needed.
    fn parse(text: &str) -> Result<Self, ScheduleError> {
        let bad = |why: String| {
            ScheduleError(format!(
                "@random {why}. Write it like \"@random 1/day\", \"@random 4/day gap 3h\" or \"@random 4/day gap 3h 09:00-21:00\""
            ))
        };
        let (mut times, mut gap_secs, mut window) = (None, 0, (0, DAY_SECS));
        let mut words = text.split_whitespace();
        while let Some(word) = words.next() {
            let word = word.to_ascii_lowercase();
            if let Some(n) = word.strip_suffix("/day") {
                let n = n.parse().ok().filter(|n| (1..=MAX_RANDOM_TIMES).contains(n));
                times = Some(n.ok_or_else(|| bad(format!("takes 1 to {MAX_RANDOM_TIMES} runs a day, not {word:?}")))?);
            } else if word == "gap" {
                let secs = words.next().and_then(duration_secs).filter(|secs| *secs < DAY_SECS);
                gap_secs = secs.ok_or_else(|| bad("needs a time shorter than a day after gap, like \"gap 3h\" or \"gap 1h30m\"".into()))?;
            } else if let Some((from, to)) = word.split_once('-') {
                let both = clock_secs(from).zip(clock_secs(to)).filter(|(from, to)| from < to);
                window = both.ok_or_else(|| bad(format!("needs a part of the day like 09:00-21:00, not {word:?}")))?;
            } else {
                return Err(bad(format!("does not know {word:?}")));
            }
        }
        let times = times.ok_or_else(|| bad("needs the runs a day, like 4/day".into()))?;
        let random = Random { times, gap_secs, from_secs: window.0, to_secs: window.1 };
        // After the gaps, the last run of the day still needs a minute to start in.
        if gap_secs * i64::from(times - 1) > window.1 - window.0 - 60 {
            let part = if random.whole_day() { "a day".to_string() } else { format!("{}-{}", clock_text(window.0), clock_text(window.1)) };
            return Err(bad(format!("cannot fit {times} runs that are {} apart into {part}", duration_words(gap_secs))));
        }
        Ok(random)
    }

    fn whole_day(&self) -> bool {
        (self.from_secs, self.to_secs) == (0, DAY_SECS)
    }

    /// "4 times a day at random times, at least 3 hours apart, between
    /// 09:00 and 21:00".
    fn describe(&self) -> String {
        let mut text = match self.times {
            1 => "Once a day at a random time".to_string(),
            n => format!("{n} times a day at random times"),
        };
        if self.gap_secs > 0 {
            text += &format!(", at least {} apart", duration_words(self.gap_secs));
        }
        if !self.whole_day() {
            text += &format!(", between {} and {}", clock_text(self.from_secs), clock_text(self.to_secs));
        }
        text
    }

    /// When the next run starts, chosen after the run before it ended: a
    /// whole minute after `now`.
    ///
    /// - `last_end`: when the last run of the schedule ended. The next one
    ///   starts no sooner than the gap after it.
    /// - `started`: when the runs of the schedule started. Those of a day
    ///   are counted, so the day gets its runs and no more.
    /// - `roll`: a random number from 0 up to, not with, 1.
    ///
    /// The runs the day still owes are that many random points in the time
    /// it has left, each one the gap after the one before. The time chosen
    /// here is the first of them, so each choice sees how the day really
    /// went: a run that took long, a Mac that slept. When not all of them
    /// fit any more, the day has fewer runs; when none fits, the time is in
    /// the next day.
    pub fn pick<Tz: TimeZone>(
        &self,
        now: &DateTime<Tz>,
        last_end: Option<&DateTime<Tz>>,
        started: &[DateTime<Tz>],
        roll: f64,
    ) -> Option<DateTime<Tz>> {
        let tz = now.timezone();
        let gap = Duration::seconds(self.gap_secs);
        let free = last_end.map(|end| end.clone() + gap).filter(|free| free > now).unwrap_or_else(|| now.clone()).naive_local();
        // Whole minutes, as cron has them: `free` itself, or the first one after it.
        let floor = free.with_second(0)?.with_nanosecond(0)?;
        let mut first = if floor < free { floor + Duration::minutes(1) } else { floor };
        if first <= now.naive_local() {
            first += Duration::minutes(1);
        }
        let mut day = first.date();
        // The day of `first`, or the one after it when that day has no room:
        // a gap is shorter than a day.
        for _ in 0..3 {
            let midnight = day.and_time(NaiveTime::MIN);
            let open = (midnight + Duration::seconds(self.from_secs)).max(first);
            let last = midnight + Duration::seconds(self.to_secs) - Duration::minutes(1);
            let done = started.iter().filter(|t| t.naive_local().date() == day).count() as u32;
            // With `left` runs to come, this one starts early enough for
            // the gaps of the others.
            let latest = |left: u32| last - gap * (left as i32 - 1);
            let mut left = self.times.saturating_sub(done);
            while left > 0 && open > latest(left) {
                left -= 1;
            }
            if left > 0 {
                let room = (latest(left) - open).num_minutes();
                // The first of `left` random points in `room`.
                let share = 1.0 - (1.0 - roll.clamp(0.0, 1.0)).powf(1.0 / f64::from(left));
                let at = open + Duration::minutes((((room + 1) as f64 * share) as i64).min(room));
                // An hour that does not exist (the clock goes forward): the next one.
                let found = earliest(&tz, &at).or_else(|| earliest(&tz, &(at + Duration::hours(1))))?;
                // An hour that comes twice (the clock goes back) may give the first one, already past.
                return Some(if found > *now { found } else { now.clone() + Duration::minutes(1) });
            }
            day = day.succ_opt()?;
        }
        None
    }
}

impl Cron {
    pub fn parse(text: &str) -> Result<Self, ScheduleError> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(ScheduleError(format!(
                "a cron expression has 5 fields (minute hour day-of-month month day-of-week), {text:?} has {}",
                fields.len()
            )));
        }
        let minutes = field(fields[0], "minute", 0, 59, &[])?;
        let hours = field(fields[1], "hour", 0, 23, &[])?;
        let days = field(fields[2], "day-of-month", 1, 31, &[])?;
        let months = field(fields[3], "month", 1, 12, &MONTHS)?;
        // 7 is Sunday too.
        let mut weekdays = field(fields[4], "day-of-week", 0, 7, &WEEKDAYS)?;
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays | 1) & 0x7f;
        }
        Ok(Cron {
            minutes,
            hours: hours as u32,
            days: days as u32,
            months: months as u16,
            weekdays: weekdays as u8,
            day_star: fields[2].starts_with('*'),
            weekday_star: fields[4].starts_with('*'),
        })
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        let dom = self.days & (1 << date.day()) != 0;
        let dow = self.weekdays & (1 << date.weekday().num_days_from_sunday()) != 0;
        if self.day_star || self.weekday_star { dom && dow } else { dom || dow }
    }

    pub fn next_after<Tz: TimeZone>(&self, after: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        let tz = after.timezone();
        let start = after.naive_local();
        let mut t = start.with_second(0)?.with_nanosecond(0)? + Duration::minutes(1);
        let limit = start + Duration::days(LOOKAHEAD_DAYS);
        while t < limit {
            if self.months & (1 << t.month()) == 0 {
                let (y, m) = if t.month() == 12 { (t.year() + 1, 1) } else { (t.year(), t.month() + 1) };
                t = NaiveDate::from_ymd_opt(y, m, 1)?.and_time(NaiveTime::MIN);
                continue;
            }
            if !self.day_matches(t.date()) {
                t = t.date().succ_opt()?.and_time(NaiveTime::MIN);
                continue;
            }
            if self.hours & (1 << t.hour()) == 0 {
                t = t.with_minute(0)? + Duration::hours(1);
                continue;
            }
            if self.minutes & (1 << t.minute()) == 0 {
                t += Duration::minutes(1);
                continue;
            }
            if let Some(found) = earliest(&tz, &t).filter(|found| found > after) {
                return Some(found);
            }
            t += Duration::minutes(1);
        }
        None
    }

    fn describe(&self) -> String {
        let minutes = bits(self.minutes, 0, 59);
        let hours = bits(self.hours as u64, 0, 23);
        let time = match (minutes.as_slice(), hours.as_slice()) {
            ([m], [h]) => format!("At {h:02}:{m:02}"),
            ([m], hs) if hs.len() == 24 => format!("Every hour at minute {m}"),
            ([m], hs) => {
                let list: Vec<String> = hs.iter().map(|h| format!("{h:02}:{m:02}")).collect();
                format!("At {}", join_and(&list))
            }
            (ms, hs) if hs.len() == 24 && ms.len() == 60 => "Every minute".to_string(),
            (ms, hs) if hs.len() == 24 => match step_of(ms, 60) {
                Some(step) => format!("Every {step} minutes"),
                None => return self.fallback(),
            },
            _ => return self.fallback(),
        };
        let mut parts = vec![time];
        let weekdays = bits(self.weekdays as u64, 0, 6);
        let days = bits(self.days as u64, 1, 31);
        let weekday_text = || -> String {
            if weekdays == [1, 2, 3, 4, 5] {
                "on weekdays".to_string()
            } else if weekdays == [0, 6] {
                "on weekends".to_string()
            } else {
                let names: Vec<String> = weekdays.iter().map(|d| WEEKDAY_NAMES[*d as usize].to_string()).collect();
                format!("on {}", join_and(&names))
            }
        };
        let day_text = || -> String {
            let list: Vec<String> = days.iter().map(|d| d.to_string()).collect();
            format!("on day {} of the month", join_and(&list))
        };
        match (self.day_star, self.weekday_star) {
            (true, true) => {}
            (true, false) => parts.push(weekday_text()),
            (false, true) => parts.push(day_text()),
            (false, false) => parts.push(format!("{} or {}", day_text(), weekday_text())),
        }
        let months = bits(self.months as u64, 1, 12);
        if months.len() != 12 {
            let names: Vec<String> = months.iter().map(|m| MONTH_NAMES[*m as usize - 1].to_string()).collect();
            parts.push(format!("in {}", join_and(&names)));
        }
        parts.join(" ")
    }

    fn fallback(&self) -> String {
        "Custom cron schedule".to_string()
    }
}

/// The set bits between `low` and `high`, in order.
fn bits(mask: u64, low: u32, high: u32) -> Vec<u32> {
    (low..=high).filter(|i| mask & (1 << i) != 0).collect()
}

/// `[0, 15, 30, 45]` in 60 is every 15.
fn step_of(values: &[u32], size: u32) -> Option<u32> {
    let first = *values.first()?;
    if first != 0 || values.len() < 2 {
        return None;
    }
    let step = values[1];
    (step > 0 && size.is_multiple_of(step) && values.iter().enumerate().all(|(i, v)| *v == i as u32 * step)
        && values.len() as u32 == size / step)
        .then_some(step)
}

fn join_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// One field as a bit mask: bit `i` set when value `i` matches.
fn field(text: &str, name: &str, low: u32, high: u32, names: &[&str]) -> Result<u64, ScheduleError> {
    let bad = |why: &str| ScheduleError(format!("{name} field {text:?}: {why}"));
    let mut mask = 0u64;
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => {
                let step: u32 = step.parse().map_err(|_| bad("the step after / must be a number"))?;
                if step == 0 {
                    return Err(bad("the step cannot be 0"));
                }
                (range, step)
            }
            None => (item, 1),
        };
        let (from, to) = if range == "*" {
            (low, high)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a, low, high, names).ok_or_else(|| bad("bad range start"))?, value(b, low, high, names).ok_or_else(|| bad("bad range end"))?)
        } else {
            let v = value(range, low, high, names).ok_or_else(|| bad(&format!("use {low}-{high}")))?;
            // "5/10" means from 5 to the end, every 10.
            (v, if item.contains('/') { high } else { v })
        };
        if from > to {
            return Err(bad("a range must go from low to high"));
        }
        let mut v = from;
        while v <= to {
            mask |= 1 << v;
            v += step;
        }
    }
    Ok(mask)
}

fn value(text: &str, low: u32, high: u32, names: &[&str]) -> Option<u32> {
    let lower = text.to_ascii_lowercase();
    if let Some(i) = names.iter().position(|n| *n == lower) {
        // Month names start at 1, weekday names at 0.
        return Some(i as u32 + low);
    }
    let v: u32 = text.parse().ok()?;
    (low..=high).contains(&v).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Utc};

    fn at(s: &str) -> DateTime<Utc> {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap().and_utc()
    }

    fn next(expr: &str, from: &str) -> String {
        Schedule::parse(expr).unwrap().next_after(&at(from)).unwrap().format("%Y-%m-%d %H:%M %a").to_string()
    }

    #[test]
    fn always_has_no_times() {
        for text in ["@always", " @ALWAYS "] {
            let s = Schedule::parse(text).unwrap();
            assert!(s.is_always() && !s.is_once());
            assert_eq!(s.next_after(&at("2026-10-28 08:59")), None);
            assert_eq!(s.describe(), "Always on");
        }
        assert_eq!(resolve("@always", &at("2026-10-28 08:59")).unwrap(), "@always");
    }

    fn random(text: &str) -> Random {
        match Schedule::parse(text).unwrap() {
            Schedule::Random(random) => random,
            other => panic!("{text}: {other:?}"),
        }
    }

    /// The time `random` chooses at `now`, as text. `ended` is the end of
    /// the last run; `started` are the starts of the runs so far.
    fn picked(text: &str, now: &str, ended: Option<&str>, started: &[&str], roll: f64) -> String {
        let started: Vec<DateTime<Utc>> = started.iter().map(|s| at(s)).collect();
        let found = random(text).pick(&at(now), ended.map(at).as_ref(), &started, roll).unwrap();
        found.format("%Y-%m-%d %H:%M").to_string()
    }

    /// The last time a choice can give. A real roll is always less than 1.
    const LAST: f64 = 1.0;

    #[test]
    fn random_has_no_list_of_times() {
        for text in ["@random 4/day gap 3h", " @RANDOM 4/Day GAP 3H "] {
            let s = Schedule::parse(text).unwrap();
            assert!(s.is_random() && !s.is_once() && !s.is_always());
            assert_eq!(s.next_after(&at("2026-10-28 08:59")), None);
        }
        assert_eq!(resolve("@random 1/day", &at("2026-10-28 08:59")).unwrap(), "@random 1/day");
    }

    #[test]
    fn random_in_words() {
        let d = |s: &str| Schedule::parse(s).unwrap().describe();
        assert_eq!(d("@random 1/day"), "Once a day at a random time");
        assert_eq!(d("@random 4/day gap 3h"), "4 times a day at random times, at least 3 hours apart");
        assert_eq!(d("@random 2/day gap 1h30m"), "2 times a day at random times, at least 1 hour 30 minutes apart");
        assert_eq!(d("@random 09:00-21:00 gap 90m 3/day"), "3 times a day at random times, at least 1 hour 30 minutes apart, between 09:00 and 21:00");
        assert_eq!(d("@random 1/day 9:00-24:00"), "Once a day at a random time, between 09:00 and 24:00");
    }

    #[test]
    fn random_errors_say_how_to_write_it() {
        let e = |s: &str| Schedule::parse(s).unwrap_err().0;
        for bad in [
            "@random",
            "@random 0/day",
            "@random 101/day",
            "@random four/day",
            "@random 4/day gap",
            "@random 4/day gap soon",
            "@random 4/day gap 24h",
            "@random 4/day often",
            "@random 4/day 21:00-09:00",
            "@random 4/day 09:00-25:00",
            "@random 4/day 09:60-21:00",
            "@random 4/day gap 1h 30m",
        ] {
            assert!(e(bad).contains("@random 4/day gap 3h"), "{bad}: {}", e(bad));
        }
        assert!(e("@random gap 3h").contains("runs a day"));
        // 3 gaps of 8 hours leave no minute of the day for the last run.
        assert!(e("@random 4/day gap 8h").contains("cannot fit 4 runs that are 8 hours apart into a day"));
        assert!(e("@random 2/day gap 3h 09:00-12:00").contains("into 09:00-12:00"));
        assert!(Schedule::parse("@random 4/day gap 7h59m").is_ok());
        assert!(Schedule::parse("@random 2/day gap 2h59m 09:00-12:00").is_ok());
    }

    #[test]
    fn the_first_random_time_leaves_room_for_the_others() {
        // 4 runs, 3 gaps of 3 hours: the first one starts by 14:59.
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 00:00", None, &[], 0.0), "2026-10-28 00:01");
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 00:00", None, &[], LAST), "2026-10-28 14:59");
        // The least of 4 random points in 15 hours: half of the choices are in the first 2.4 hours.
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 00:00", None, &[], 0.5), "2026-10-28 02:24");
        assert_eq!(picked("@random 1/day", "2026-10-28 00:00", None, &[], 0.5), "2026-10-28 12:00");
        assert_eq!(picked("@random 1/day", "2026-10-28 00:00", None, &[], LAST), "2026-10-28 23:59");
    }

    #[test]
    fn the_next_random_time_waits_for_the_gap_after_the_last_end() {
        // The first run started 08:00 and ended 08:30: 3 are left, from 11:30 to 17:59.
        let (text, started) = ("@random 4/day gap 3h", ["2026-10-28 08:00"]);
        assert_eq!(picked(text, "2026-10-28 08:30", Some("2026-10-28 08:30"), &started, 0.0), "2026-10-28 11:30");
        assert_eq!(picked(text, "2026-10-28 08:30", Some("2026-10-28 08:30"), &started, LAST), "2026-10-28 17:59");
        // The gap is over already: from now on.
        assert_eq!(picked(text, "2026-10-28 13:10", Some("2026-10-28 08:30"), &started, 0.0), "2026-10-28 13:11");
    }

    #[test]
    fn a_day_that_has_its_runs_gets_no_more() {
        assert_eq!(picked("@random 1/day", "2026-10-28 10:05", Some("2026-10-28 10:05"), &["2026-10-28 10:00"], 0.0), "2026-10-29 00:00");
        assert_eq!(picked("@random 1/day", "2026-10-28 10:05", Some("2026-10-28 10:05"), &["2026-10-28 10:00"], LAST), "2026-10-29 23:59");
        // The gap goes over midnight: the last run ended 23:00.
        let started = ["2026-10-28 01:00", "2026-10-28 07:00", "2026-10-28 15:00", "2026-10-28 22:50"];
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 23:00", Some("2026-10-28 23:00"), &started, 0.0), "2026-10-29 02:00");
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 23:00", Some("2026-10-28 23:00"), &started, LAST), "2026-10-29 14:59");
    }

    #[test]
    fn a_late_day_has_fewer_runs() {
        // At 22:00 only one run fits before midnight.
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 22:00", None, &[], 0.0), "2026-10-28 22:01");
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 22:00", None, &[], LAST), "2026-10-28 23:59");
        // At 18:00 two fit: the first one by 20:59. At 17:00 three fit: the first one by 17:59.
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 18:00", None, &[], LAST), "2026-10-28 20:59");
        assert_eq!(picked("@random 4/day gap 3h", "2026-10-28 17:00", None, &[], LAST), "2026-10-28 17:59");
    }

    #[test]
    fn random_times_stay_in_their_part_of_the_day() {
        let text = "@random 2/day gap 2h 09:00-21:00";
        assert_eq!(picked(text, "2026-10-28 07:00", None, &[], 0.0), "2026-10-28 09:00");
        assert_eq!(picked(text, "2026-10-28 07:00", None, &[], LAST), "2026-10-28 18:59");
        assert_eq!(picked(text, "2026-10-28 18:30", Some("2026-10-28 18:30"), &["2026-10-28 18:00"], 0.0), "2026-10-28 20:30");
        assert_eq!(picked(text, "2026-10-28 18:30", Some("2026-10-28 18:30"), &["2026-10-28 18:00"], LAST), "2026-10-28 20:59");
        // The gap ends after 21:00, or it is after 21:00: the next time is in the next day.
        assert_eq!(picked(text, "2026-10-28 19:30", Some("2026-10-28 19:30"), &["2026-10-28 19:00"], 0.0), "2026-10-29 09:00");
        assert_eq!(picked(text, "2026-10-28 21:30", None, &[], 0.0), "2026-10-29 09:00");
    }

    #[test]
    fn random_times_are_after_now_to_the_minute() {
        let now = Utc.with_ymd_and_hms(2026, 10, 28, 14, 7, 13).unwrap();
        let found = random("@random 1/day").pick(&now, None, &[], 0.0).unwrap();
        assert_eq!(found, at("2026-10-28 14:08"));
        // The gap ends at 15:30:20: the first whole minute after it.
        let ended = Utc.with_ymd_and_hms(2026, 10, 28, 12, 30, 20).unwrap();
        let found = random("@random 4/day gap 3h").pick(&now, Some(&ended), &[at("2026-10-28 12:00")], 0.0).unwrap();
        assert_eq!(found, at("2026-10-28 15:31"));
    }

    /// 60 days of runs, each chosen when the one before it ended.
    fn days_of_runs(text: &str, run_minutes: i64) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        let random = random(text);
        let mut seed: u64 = 42;
        let mut now = at("2026-10-28 00:00");
        let mut runs: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
        while now < at("2026-12-27 00:00") {
            // A small generator: the test gives the same times every time.
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let roll = (seed >> 11) as f64 / (1u64 << 53) as f64;
            let started: Vec<DateTime<Utc>> = runs.iter().map(|r| r.0).collect();
            let start = random.pick(&now, runs.last().map(|r| &r.1), &started, roll).unwrap();
            assert!(start > now, "{start} is not after {now}");
            now = start + Duration::minutes(run_minutes);
            runs.push((start, now));
        }
        runs
    }

    fn per_day(runs: &[(DateTime<Utc>, DateTime<Utc>)]) -> Vec<usize> {
        let first = runs[0].0.date_naive();
        let mut days = vec![0; 60];
        for (start, _) in runs {
            let day = (start.date_naive() - first).num_days() as usize;
            if day < days.len() {
                days[day] += 1;
            }
        }
        days
    }

    #[test]
    fn every_day_gets_its_random_runs_with_their_gaps() {
        let runs = days_of_runs("@random 4/day gap 3h", 0);
        assert_eq!(per_day(&runs), vec![4; 60]);
        for pair in runs.windows(2) {
            assert!(pair[1].0 - pair[0].1 >= Duration::hours(3), "{} then {}", pair[0].1, pair[1].0);
        }
        // Not a fixed pattern: the first run of the day comes at many times.
        let firsts: std::collections::BTreeSet<u32> = runs.iter().step_by(4).map(|r| r.0.hour()).collect();
        assert!(firsts.len() >= 6, "{firsts:?}");
    }

    #[test]
    fn long_runs_keep_the_gap_and_never_add_a_run() {
        // A run of 50 minutes takes room from the day: the gap counts from its end.
        let runs = days_of_runs("@random 4/day gap 3h 08:00-22:00", 50);
        for pair in runs.windows(2) {
            assert!(pair[1].0 - pair[0].1 >= Duration::hours(3), "{} then {}", pair[0].1, pair[1].0);
        }
        for (start, _) in &runs {
            assert!((8..22).contains(&start.hour()), "{start}");
        }
        let days = per_day(&runs);
        assert!(days.iter().all(|n| (1..=4).contains(n)), "{days:?}");
        assert!(days.iter().sum::<usize>() >= 60 * 3, "{days:?}");
    }

    #[test]
    fn wednesday_at_nine() {
        // 2026-10-28 is a Wednesday.
        assert_eq!(next("0 9 * * 3", "2026-10-28 08:59"), "2026-10-28 09:00 Wed");
        assert_eq!(next("0 9 * * wed", "2026-10-28 09:00"), "2026-11-04 09:00 Wed");
        assert_eq!(next("0 9 * * WED", "2026-10-26 10:00"), "2026-10-28 09:00 Wed");
    }

    #[test]
    fn steps_lists_and_ranges() {
        assert_eq!(next("*/15 * * * *", "2026-10-28 10:07"), "2026-10-28 10:15 Wed");
        assert_eq!(next("5/20 * * * *", "2026-10-28 10:26"), "2026-10-28 10:45 Wed");
        assert_eq!(next("30 8 * * mon-fri", "2026-10-30 09:00"), "2026-11-02 08:30 Mon");
        assert_eq!(next("0 0 1,15 * *", "2026-10-02 00:00"), "2026-10-15 00:00 Thu");
        assert_eq!(next("0 12 * jan *", "2026-10-28 00:00"), "2027-01-01 12:00 Fri");
    }

    #[test]
    fn sunday_is_zero_and_seven() {
        assert_eq!(next("0 10 * * 7", "2026-10-28 00:00"), "2026-11-01 10:00 Sun");
        assert_eq!(next("0 10 * * 0", "2026-10-28 00:00"), "2026-11-01 10:00 Sun");
    }

    #[test]
    fn day_of_month_or_day_of_week_when_both_are_set() {
        // Classic cron: the 1st of the month OR any Friday.
        assert_eq!(next("0 0 1 * fri", "2026-10-28 00:00"), "2026-10-30 00:00 Fri");
        assert_eq!(next("0 0 1 * fri", "2026-10-30 00:00"), "2026-11-01 00:00 Sun");
        // With a star in one field both must match.
        assert_eq!(next("0 0 */1 * fri", "2026-10-28 00:00"), "2026-10-30 00:00 Fri");
    }

    #[test]
    fn rare_dates() {
        assert_eq!(next("0 0 29 2 *", "2026-10-28 00:00"), "2028-02-29 00:00 Tue");
        assert!(Schedule::parse("0 0 31 2 *").unwrap().next_after(&at("2026-10-28 00:00")).is_none());
    }

    #[test]
    fn macros() {
        assert_eq!(next("@daily", "2026-10-28 10:00"), "2026-10-29 00:00 Thu");
        assert_eq!(next("@hourly", "2026-10-28 10:00"), "2026-10-28 11:00 Wed");
        assert_eq!(next("@weekly", "2026-10-28 10:00"), "2026-11-01 00:00 Sun");
        assert_eq!(next("@monthly", "2026-10-28 10:00"), "2026-11-01 00:00 Sun");
    }

    #[test]
    fn at_runs_once() {
        let s = Schedule::parse("@at 2026-11-05 09:00").unwrap();
        assert!(s.is_once());
        assert_eq!(s.next_after(&at("2026-10-28 00:00")).unwrap(), at("2026-11-05 09:00"));
        assert!(s.next_after(&at("2026-11-05 09:00")).is_none());
        assert_eq!(Schedule::parse("@at 2026-11-05T09:00").unwrap(), s);
    }

    #[test]
    fn at_keeps_seconds() {
        let s = Schedule::parse("@at 2026-11-05 09:00:30").unwrap();
        assert_eq!(s.next_after(&at("2026-11-05 09:00")).unwrap().format("%H:%M:%S").to_string(), "09:00:30");
        assert_eq!(s.describe(), "Once, on Thu 5 Nov 2026 at 09:00:30");
    }

    #[test]
    fn in_becomes_at_from_now() {
        let now = Utc.with_ymd_and_hms(2026, 10, 29, 14, 7, 13).unwrap();
        let r = |s: &str| resolve(s, &now).unwrap();
        assert_eq!(r("@in 20m"), "@at 2026-10-29 14:27:13");
        assert_eq!(r("@in 1h30m"), "@at 2026-10-29 15:37:13");
        assert_eq!(r("@in 1h 30m"), "@at 2026-10-29 15:37:13");
        assert_eq!(r("@in 45s"), "@at 2026-10-29 14:07:58");
        assert_eq!(r("@in 2 days"), "@at 2026-10-31 14:07:13");
        assert_eq!(r("@IN 10 Minutes"), "@at 2026-10-29 14:17:13");
        // Other schedules come back as they are.
        assert_eq!(r("0 9 * * wed"), "0 9 * * wed");
        assert_eq!(r("@at 2026-11-05 09:00"), "@at 2026-11-05 09:00");
        assert!(Schedule::parse(&r("@in 20m")).unwrap().is_once());
    }

    #[test]
    fn in_errors() {
        let now = Utc.with_ymd_and_hms(2026, 10, 29, 14, 7, 13).unwrap();
        let e = |s: &str| resolve(s, &now).unwrap_err().0;
        for bad in ["@in", "@in 0m", "@in 20", "@in m", "@in 20 parsecs", "@in -5m", "@in 99999999999999999999s", "@in 10000d"] {
            assert!(e(bad).contains("@in"), "{bad}: {}", e(bad));
        }
        // Not resolved: the daemon resolves it when the job is saved.
        assert!(Schedule::parse("@in 20m").unwrap_err().0.contains("@in"));
    }

    #[test]
    fn local_offset_is_used() {
        let tz = FixedOffset::east_opt(3600).unwrap();
        let from = tz.with_ymd_and_hms(2026, 10, 28, 8, 0, 0).unwrap();
        let found = Schedule::parse("0 9 * * *").unwrap().next_after(&from).unwrap();
        assert_eq!(found.format("%H:%M %z").to_string(), "09:00 +0100");
    }

    #[test]
    fn errors_name_the_field() {
        let e = |s: &str| Schedule::parse(s).unwrap_err().0;
        assert!(e("0 9 * *").contains("5 fields"));
        assert!(e("60 9 * * *").contains("minute"));
        assert!(e("0 24 * * *").contains("hour"));
        assert!(e("0 9 * * funday").contains("day-of-week"));
        assert!(e("*/0 * * * *").contains("step"));
        assert!(e("0 9 5-1 * *").contains("low to high"));
        assert!(e("@sometimes").contains("unknown schedule"));
        assert!(e("@at tomorrow").contains("@at"));
    }

    #[test]
    fn descriptions() {
        let d = |s: &str| Schedule::parse(s).unwrap().describe();
        assert_eq!(d("0 9 * * wed"), "At 09:00 on Wednesday");
        assert_eq!(d("30 8 * * 1-5"), "At 08:30 on weekdays");
        assert_eq!(d("0 9,17 * * *"), "At 09:00 and 17:00");
        assert_eq!(d("*/15 * * * *"), "Every 15 minutes");
        assert_eq!(d("0 * * * *"), "Every hour at minute 0");
        assert_eq!(d("0 0 1 * *"), "At 00:00 on day 1 of the month");
        assert_eq!(d("0 6 * jan,jul mon"), "At 06:00 on Monday in January and July");
        assert_eq!(d("@at 2026-11-05 09:00"), "Once, on Thu 5 Nov 2026 at 09:00");
        assert_eq!(d("1,7 9 * * *"), "Custom cron schedule");
    }
}
