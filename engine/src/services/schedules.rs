//! Runs at set times (DAF Phase 15; 02 §13.5). A schedule belongs to one person: it starts
//! their run, with their inputs, as if they had asked at that moment, and every check of a run
//! asked by hand is made again then.
//!
//! The times are a cron line in the person's own time zone; PostgreSQL knows the zones and their
//! changes of the clock. A set time makes one run at most: the run and the step to the next time
//! are one transaction. A time the Engine was not running for is written down as missed, not
//! caught up hours later. What became of each time can be read ([`task_schedule_times`]).

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use time::{Date, PrimitiveDateTime, Time};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::deliveries::{self, Settings, Wanted};
use super::tasks::{self, NewRun, TaskError};
use crate::timestamp::Timestamp;

pub const MAX_SCHEDULES: i64 = 20;
/// The least time between two set times of one schedule.
pub const MIN_GAP_MINUTES: u8 = 15;
/// A set time is still kept this long after it, if the Engine was not running.
const LATE_S: i64 = 3600;
/// Refused this often one after the other, a schedule is paused and says why.
const MAX_REFUSED: i32 = 10;
/// Set times whose outcome is kept.
const KEEP_DAYS: i32 = 90;

// --------------------------------------------------------------------------------- the times

/// A cron line: minute, hour, day of the month, month, day of the week.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: Vec<u8>,
    hours: Vec<u8>,
    days: Vec<u8>,
    months: Vec<u8>,
    /// 0 is Sunday.
    weekdays: Vec<u8>,
    /// As cron has it: when both the day of the month and of the week are given, either will do.
    either_day: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

fn field(text: &str, what: &str, least: u8, most: u8, names: &[&str]) -> Result<Vec<u8>, String> {
    let wrong = || format!("the {what} in the times is not understood; it is {least} to {most}");
    let one = |text: &str| -> Result<u8, String> {
        if let Some(at) = names.iter().position(|n| n.eq_ignore_ascii_case(text)) {
            return Ok(at as u8 + least);
        }
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(wrong());
        }
        text.parse()
            .ok()
            .filter(|n| (least..=most).contains(n))
            .ok_or_else(wrong)
    };
    let mut found = Vec::new();
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (
                range,
                step.parse::<u8>()
                    .ok()
                    .filter(|s| *s > 0)
                    .ok_or_else(wrong)?,
            ),
            None => (part, 1),
        };
        let (from, to) = if range == "*" {
            (least, most)
        } else if let Some((from, to)) = range.split_once('-') {
            (one(from)?, one(to)?)
        } else if part.contains('/') {
            (one(range)?, most)
        } else {
            let n = one(range)?;
            (n, n)
        };
        if from > to {
            return Err(wrong());
        }
        found.extend((from..=to).step_by(usize::from(step)));
    }
    found.sort_unstable();
    found.dedup();
    Ok(found)
}

impl Cron {
    pub fn parse(text: &str) -> Result<Cron, String> {
        let parts: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = parts[..] else {
            return Err(
                "the times are five fields: minute, hour, day, month, day of the week \
                 (0 7 * * 1 is Monday at 07:00)"
                    .into(),
            );
        };
        // 7 is Sunday too.
        let mut weekdays = field(weekday, "day of the week", 0, 7, &WEEKDAYS)?;
        if weekdays.contains(&7) {
            weekdays.retain(|d| *d != 7);
            if !weekdays.contains(&0) {
                weekdays.insert(0, 0);
            }
        }
        let cron = Cron {
            minutes: field(minute, "minute", 0, 59, &[])?,
            hours: field(hour, "hour", 0, 23, &[])?,
            days: field(day, "day", 1, 31, &[])?,
            months: field(month, "month", 1, 12, &MONTHS)?,
            weekdays,
            either_day: !day.starts_with('*') && !weekday.starts_with('*'),
        };
        let close = cron
            .minutes
            .windows(2)
            .any(|two| two[1] - two[0] < MIN_GAP_MINUTES)
            || (cron.minutes.len() > 1
                && 60 - cron.minutes[cron.minutes.len() - 1] + cron.minutes[0] < MIN_GAP_MINUTES);
        if close {
            return Err(format!(
                "a schedule runs every {MIN_GAP_MINUTES} minutes at most"
            ));
        }
        Ok(cron)
    }

    fn on(&self, day: Date) -> bool {
        let month_day = self.days.contains(&day.day());
        let weekday = self
            .weekdays
            .contains(&day.weekday().number_days_from_sunday());
        self.months.contains(&u8::from(day.month()))
            && if self.either_day {
                month_day || weekday
            } else {
                month_day && weekday
            }
    }

    /// The first set time after `after`, in the clock of the same place; none within nine years
    /// (30 February).
    pub fn next(&self, after: PrimitiveDateTime) -> Option<PrimitiveDateTime> {
        let mut day = after.date();
        for _ in 0..366 * 9 {
            if self.on(day) {
                for hour in &self.hours {
                    for minute in &self.minutes {
                        let at = day.with_time(Time::from_hms(*hour, *minute, 0).ok()?);
                        if at > after {
                            return Some(at);
                        }
                    }
                }
            }
            day = day.next_day()?;
        }
        None
    }
}

/// The first set time after `after` (now when none), as an instant.
async fn next_run(
    conn: &mut PgConnection,
    cron: &Cron,
    timezone: &str,
    after: Option<Timestamp>,
) -> Result<Option<Timestamp>, sqlx::Error> {
    let (after, mut local): (Timestamp, PrimitiveDateTime) = sqlx::query_as(
        "SELECT t, t AT TIME ZONE $1 FROM (SELECT COALESCE($2, clock_timestamp()) AS t) x",
    )
    .bind(timezone)
    .bind(after)
    .fetch_one(&mut *conn)
    .await?;
    // An hour the clock repeats can give an instant that has passed: the next one then.
    for _ in 0..10 {
        let Some(next) = cron.next(local) else {
            return Ok(None);
        };
        let at: Timestamp = sqlx::query_scalar("SELECT $1::timestamp AT TIME ZONE $2")
            .bind(next)
            .bind(timezone)
            .fetch_one(&mut *conn)
            .await?;
        if at > after {
            return Ok(Some(at));
        }
        local = next;
    }
    Ok(None)
}

/// Counted at most.
const MAX_PASSED: usize = 1000;

/// How many set times lie between `due` and now: the system was not running then.
async fn passed(
    conn: &mut PgConnection,
    cron: &Cron,
    timezone: &str,
    due: Timestamp,
) -> Result<usize, sqlx::Error> {
    let (mut at, now): (PrimitiveDateTime, PrimitiveDateTime) =
        sqlx::query_as("SELECT $1 AT TIME ZONE $2, clock_timestamp() AT TIME ZONE $2")
            .bind(due)
            .bind(timezone)
            .fetch_one(conn)
            .await?;
    let mut count = 0;
    while count < MAX_PASSED {
        match cron.next(at) {
            Some(next) if next <= now => (at, count) = (next, count + 1),
            _ => break,
        }
    }
    Ok(count)
}

// -------------------------------------------------------------------------------- a schedule

#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error("{0}")]
    Invalid(&'static str, String),
    #[error(
        "this cannot be undone, and the schedule would do it every time without asking: confirm that you want that"
    )]
    Unconfirmed,
    #[error("you have {MAX_SCHEDULES} schedules; remove one first")]
    TooMany,
    #[error("schedule not found")]
    NotFound,
    #[error(transparent)]
    Task(#[from] TaskError),
}

impl From<sqlx::Error> for ScheduleError {
    fn from(error: sqlx::Error) -> Self {
        ScheduleError::Task(error.into())
    }
}

pub struct NewSchedule<'a> {
    pub user_id: Uuid,
    pub organization_id: Option<Uuid>,
    pub task: &'a str,
    pub request: Option<&'a str>,
    pub inputs: Value,
    pub deliver: &'a [String],
    pub cron: &'a str,
    pub timezone: &'a str,
    /// The person knows that something that cannot be undone is done at every set time.
    pub confirmed: bool,
}

/// Makes a schedule, checked like a run asked now.
pub async fn create(
    pool: &PgPool,
    settings: &Settings,
    new: &NewSchedule<'_>,
) -> Result<Uuid, ScheduleError> {
    let cron = Cron::parse(new.cron).map_err(|e| ScheduleError::Invalid("cron", e))?;
    let wanted =
        deliveries::parse(new.deliver).map_err(|e| ScheduleError::Invalid("deliver", e))?;
    let mut tx = pool.begin().await?;
    let timezone: Option<String> = sqlx::query_scalar(
        "SELECT name FROM pg_timezone_names WHERE lower(name) = lower($1)
          ORDER BY name = $1 DESC LIMIT 1",
    )
    .bind(new.timezone.replace('\0', " "))
    .fetch_optional(&mut *tx)
    .await?;
    let timezone = timezone.ok_or_else(|| {
        ScheduleError::Invalid(
            "timezone",
            "is not known; give a name such as Asia/Kolkata or Europe/Berlin".into(),
        )
    })?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('schedules:' || $1::text, 0))")
        .bind(new.user_id)
        .execute(&mut *tx)
        .await?;
    let have: i64 = sqlx::query_scalar("SELECT count(*) FROM task_schedules WHERE user_id = $1")
        .bind(new.user_id)
        .fetch_one(&mut *tx)
        .await?;
    if have >= MAX_SCHEDULES {
        return Err(ScheduleError::TooMany);
    }
    let asked = tasks::asked(
        &mut tx,
        &NewRun {
            user_id: new.user_id,
            organization_id: new.organization_id,
            task: new.task,
            request: new.request,
            inputs: new.inputs.clone(),
            deliver: &wanted,
            settings,
            correlation_id: Uuid::nil(),
        },
    )
    .await?;
    if asked.request.once && !new.confirmed {
        return Err(ScheduleError::Unconfirmed);
    }
    let next = next_run(&mut tx, &cron, &timezone, None)
        .await?
        .ok_or_else(|| ScheduleError::Invalid("cron", "these times never come".into()))?;
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO task_schedules (id, user_id, provider_id, request_type, inputs, deliver,
                                     cron, timezone, next_run_at, confirmed)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(new.user_id)
    .bind(asked.provider_id)
    .bind(&asked.request_type)
    .bind(&new.inputs)
    .bind(json!(new.deliver))
    .bind(new.cron.split_whitespace().collect::<Vec<_>>().join(" "))
    .bind(&timezone)
    .bind(next)
    .bind(new.confirmed)
    .execute(&mut *tx)
    .await
    .map_err(|error| match error {
        // PostgreSQL writes 1e300 with all its digits.
        sqlx::Error::Database(e) if e.is_check_violation() => TaskError::TooLarge.into(),
        other => ScheduleError::from(other),
    })?;
    tx.commit().await?;
    Ok(id)
}

#[derive(Debug, sqlx::FromRow)]
struct Row {
    id: Uuid,
    task: String,
    title: String,
    request_type: String,
    inputs: Value,
    deliver: Value,
    cron: String,
    timezone: String,
    next_run_at: Option<Timestamp>,
    paused_why: Option<String>,
    created_at: Timestamp,
    times: Value,
}

/// The caller's schedules, or the one named; each with what became of its last ten times.
async fn rows(pool: &PgPool, user_id: Uuid, id: Option<Uuid>) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query_as::<_, Row>(
        "SELECT s.id, p.code AS task, p.name AS title, s.request_type, s.inputs, s.deliver, s.cron,
                s.timezone, s.next_run_at, s.paused_why, s.created_at,
                COALESCE((SELECT jsonb_agg(jsonb_build_object('at', t.due_at, 'run_id', t.run_id,
                                                              'note', t.note) ORDER BY t.due_at DESC)
                            FROM (SELECT * FROM task_schedule_times x WHERE x.schedule_id = s.id
                                   ORDER BY x.due_at DESC LIMIT 10) t), '[]') AS times
           FROM task_schedules s JOIN providers p ON p.id = s.provider_id
          WHERE s.user_id = $1 AND ($2::uuid IS NULL OR s.id = $2)
          ORDER BY s.id",
    )
    .bind(user_id)
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id, "task": r.task, "title": r.title, "request": r.request_type,
                "inputs": r.inputs, "deliver": r.deliver, "cron": r.cron,
                "timezone": r.timezone, "next_run_at": r.next_run_at,
                "paused": r.paused_why, "created_at": r.created_at, "last_times": r.times,
            })
        })
        .collect())
}

pub async fn list(pool: &PgPool, user_id: Uuid) -> Result<Vec<Value>, sqlx::Error> {
    rows(pool, user_id, None).await
}

pub async fn get(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<Value, ScheduleError> {
    rows(pool, user_id, Some(id))
        .await?
        .pop()
        .ok_or(ScheduleError::NotFound)
}

pub async fn remove(pool: &PgPool, user_id: Uuid, id: Uuid) -> Result<(), ScheduleError> {
    let gone = sqlx::query("DELETE FROM task_schedules WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected();
    if gone == 1 {
        Ok(())
    } else {
        Err(ScheduleError::NotFound)
    }
}

/// Pauses a schedule, or lets it go on from its next set time.
pub async fn pause(
    pool: &PgPool,
    user_id: Uuid,
    id: Uuid,
    paused: bool,
) -> Result<(), ScheduleError> {
    let mut tx = pool.begin().await?;
    let (cron, timezone, now_paused): (String, String, bool) = sqlx::query_as(
        "SELECT cron, timezone, next_run_at IS NULL FROM task_schedules
          WHERE id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ScheduleError::NotFound)?;
    if paused == now_paused {
        return Ok(());
    }
    let next = if paused {
        None
    } else {
        let cron = Cron::parse(&cron).map_err(|e| ScheduleError::Invalid("cron", e))?;
        next_run(&mut tx, &cron, &timezone, None).await?
    };
    sqlx::query(
        "UPDATE task_schedules SET next_run_at = $2, refused = 0,
                paused_why = CASE WHEN $2::timestamptz IS NULL THEN 'You paused it.' END
          WHERE id = $1",
    )
    .bind(id)
    .bind(next)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------- the loop

#[derive(sqlx::FromRow)]
struct Due {
    id: Uuid,
    user_id: Uuid,
    task: String,
    request_type: String,
    inputs: Value,
    deliver: sqlx::types::Json<Vec<String>>,
    cron: String,
    timezone: String,
    due_at: Timestamp,
    late: bool,
    refused: i32,
    /// It became something that cannot be undone, and nobody confirmed that it is repeated.
    unconfirmed: bool,
}

/// Starts the run of one schedule that is due, or writes down why there is none. `false`: none
/// is due.
pub async fn fire_one(pool: &PgPool, settings: &Settings) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(s) = sqlx::query_as::<_, Due>(
        "SELECT s.id, s.user_id, p.code AS task, s.request_type, s.inputs, s.deliver, s.cron,
                s.timezone, s.next_run_at AS due_at, s.refused,
                s.next_run_at < clock_timestamp() - $1 * interval '1 second' AS late,
                NOT s.confirmed AND COALESCE((p.task_definition->'requests'->s.request_type
                                                ->>'once')::boolean, false) AS unconfirmed
           FROM task_schedules s JOIN providers p ON p.id = s.provider_id
          WHERE s.next_run_at <= clock_timestamp()
          ORDER BY s.next_run_at LIMIT 1 FOR UPDATE OF s SKIP LOCKED",
    )
    .bind(LATE_S)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(false);
    };
    // The person as they are now; held, so that somebody being disabled gets no run after it.
    let organization: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT u.organization_id FROM users u
          WHERE u.id = $1 AND u.status = 'active'
            AND (u.organization_id IS NULL OR EXISTS (SELECT 1 FROM organizations o
                     WHERE o.id = u.organization_id AND o.status = 'active'))
            FOR SHARE OF u",
    )
    .bind(s.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut run = None;
    let mut note = None;
    let mut refused = 0;
    let mut pause: Option<String> = None;
    if organization.is_none() {
        pause = Some("Its owner may no longer use the system.".into());
        note = pause.clone();
    } else if s.unconfirmed {
        pause = Some(
            "What it does cannot be undone any more: make the schedule again to confirm that."
                .into(),
        );
        note = pause.clone();
    } else if s.late {
        note = Some("Missed: the system was not running at that time.".to_string());
        refused = s.refused;
    } else {
        let outcome = match deliveries::parse(&s.deliver.0) {
            Err(problem) => Err(problem),
            Ok(wanted) => start(&mut tx, settings, &s, organization.flatten(), &wanted).await?,
        };
        match outcome {
            Ok((id, true)) => run = Some(id),
            Ok((id, false)) => {
                run = Some(id);
                note =
                    Some("The run before it was still under way, so no other was started.".into());
            }
            Err(problem) => {
                // A worker that does not pass its checks comes back without the person doing
                // anything: the schedule goes on.
                refused = if problem == TaskError::NotChecked.to_string() {
                    s.refused
                } else {
                    s.refused + 1
                };
                let said: String = problem.chars().take(250).collect();
                if refused >= MAX_REFUSED {
                    pause = Some(format!("Refused {refused} times: {said}"));
                }
                note = Some(format!("Not started: {said}"));
            }
        }
    }
    let next = match (&pause, Cron::parse(&s.cron)) {
        (None, Ok(cron)) => next_run(&mut tx, &cron, &s.timezone, None).await?,
        _ => None,
    };
    let more = match Cron::parse(&s.cron) {
        Ok(cron) => passed(&mut tx, &cron, &s.timezone, s.due_at).await?,
        Err(_) => 0,
    };
    if more > 0 {
        let so_far = note.map(|n| n + " ").unwrap_or_default();
        note = Some(format!(
            "{so_far}{more}{} later set time(s) passed meanwhile and are not made up for.",
            if more == MAX_PASSED { " or more" } else { "" }
        ));
    }
    if next.is_none() && pause.is_none() {
        pause = Some("Its times never come again.".into());
    }
    sqlx::query(
        "INSERT INTO task_schedule_times (schedule_id, due_at, run_id, note)
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(s.id)
    .bind(s.due_at)
    .bind(run)
    .bind(&note)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE task_schedules SET next_run_at = $2, paused_why = left($3, 300), refused = $4
          WHERE id = $1",
    )
    .bind(s.id)
    .bind(if pause.is_some() { None } else { next })
    .bind(&pause)
    .bind(refused)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(schedule = %s.id, started = run.is_some(), paused = pause.is_some(), "schedule due");
    Ok(true)
}

/// The run of a set time, in a step of its own: what goes wrong in it leaves nothing behind and
/// does not hold up the schedule. `Ok((run, new))`, or why there is none.
async fn start(
    conn: &mut PgConnection,
    settings: &Settings,
    s: &Due,
    organization_id: Option<Uuid>,
    wanted: &[Wanted],
) -> Result<Result<(Uuid, bool), String>, sqlx::Error> {
    let mut step = conn.begin().await?;
    let started = tasks::start_on(
        &mut step,
        &NewRun {
            user_id: s.user_id,
            organization_id,
            task: &s.task,
            request: Some(&s.request_type),
            inputs: s.inputs.clone(),
            deliver: wanted,
            settings,
            correlation_id: Uuid::now_v7(),
        },
    )
    .await;
    match started {
        Ok(started) => {
            step.commit().await?;
            Ok(Ok((started.run_id, started.created)))
        }
        Err(error) => {
            step.rollback().await?;
            Ok(Err(match error {
                TaskError::Database(error) => {
                    tracing::error!(%error, schedule = %s.id, "a scheduled run could not be started");
                    "an error of the system itself".into()
                }
                other => other.to_string(),
            }))
        }
    }
}

pub async fn run_loop(pool: PgPool, settings: Settings, shutdown: CancellationToken) {
    loop {
        match fire_one(&pool, &settings).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => tracing::error!(%error, "the schedules could not be read"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

/// Deletes what became of set times long ago.
pub async fn clean(pool: &PgPool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM task_schedule_times WHERE due_at < now() - make_interval(days => $1)",
    )
    .bind(KEEP_DAYS)
    .execute(pool)
    .await?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> PrimitiveDateTime {
        let n: Vec<i32> = text
            .split(['-', ' ', ':'])
            .map(|p| p.parse().unwrap())
            .collect();
        Date::from_calendar_date(n[0], time::Month::try_from(n[1] as u8).unwrap(), n[2] as u8)
            .unwrap()
            .with_time(Time::from_hms(n[3] as u8, n[4] as u8, 0).unwrap())
    }

    #[test]
    fn the_next_time_is_the_one_cron_means() {
        // 2026-12-15 is a Tuesday.
        for (cron, after, next) in [
            ("0 7 * * 1", "2026-12-15 10:00", "2026-12-21 07:00"),
            ("0 7 * * MON-fri", "2026-12-18 07:00", "2026-12-21 07:00"),
            ("*/15 * * * *", "2026-12-15 10:00", "2026-12-15 10:15"),
            ("0,30 9-17/4 * * *", "2026-12-15 13:30", "2026-12-15 17:00"),
            ("5 0 1 jan *", "2026-12-15 10:00", "2027-01-01 00:05"),
            ("0 0 29 2 *", "2026-12-15 10:00", "2028-02-29 00:00"),
            ("0 8 13 * 5", "2026-12-15 10:00", "2026-12-18 08:00"),
            ("0 8 * * 7", "2026-12-15 10:00", "2026-12-20 08:00"),
            ("0 8 * * 5-7", "2026-12-19 10:00", "2026-12-20 08:00"),
            ("59 23 31 12 *", "2026-12-31 23:59", "2027-12-31 23:59"),
        ] {
            assert_eq!(
                Cron::parse(cron).unwrap().next(at(after)),
                Some(at(next)),
                "{cron}"
            );
        }
        assert_eq!(
            Cron::parse("0 0 30 2 *")
                .unwrap()
                .next(at("2026-12-15 10:00")),
            None
        );
    }

    #[test]
    fn times_that_are_not_understood_or_too_often_are_refused() {
        for bad in [
            "",
            "* * * * *",
            "*/5 * * * *",
            "0,10 * * * *",
            "0,50 * * * *",
            "0 7 * *",
            "60 7 * * *",
            "0 24 * * *",
            "0 7 0 * *",
            "0 7 * 13 *",
            "0 7 * * 8",
            "0 7 * * x",
            "0/0 7 * * *",
            "0 9-7 * * *",
            "@daily",
            "0 7 * * 1 2026",
            "-1 7 * * *",
            "0 7 , * *",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad}");
        }
    }
}
