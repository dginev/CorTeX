#![allow(clippy::extra_unused_lifetimes)]
use chrono::prelude::*;
use diesel::result::Error;
use diesel::*;
use serde::Serialize;
use std::collections::HashSet;

// use super::messages::*;
// use super::tasks::Task;
// use crate::helpers::TaskStatus;
use crate::backend::progress_report;
use crate::concerns::CortexInsertable;
use crate::helpers::TaskStatus;
use crate::models::{Corpus, Service};
use crate::schema::historical_runs;

#[derive(Identifiable, Queryable, Associations, Clone, Debug, PartialEq, Eq, QueryableByName)]
#[diesel(table_name = historical_runs)]
#[diesel(belongs_to(Corpus, foreign_key = corpus_id))]
#[diesel(belongs_to(Service, foreign_key = service_id))]
/// Historical `(Corpus, Service)` run records
pub struct HistoricalRun {
  /// id of the historical run
  pub id: i32,
  /// id of the service owning this task
  pub service_id: i32,
  /// id of the corpus hosting this task
  pub corpus_id: i32,
  /// total tasks in run
  pub total: i32,
  /// invalid tasks in run
  pub invalid: i32,
  /// fatal results in run
  pub fatal: i32,
  /// error results in run
  pub error: i32,
  /// warning results in run
  pub warning: i32,
  /// results with no notable problems in run
  pub no_problem: i32,
  /// tasks still in progress at end of run
  pub in_progress: i32,
  /// start timestamp of run
  pub start_time: NaiveDateTime,
  /// end timestamp of run, i.e. timestamp of next run initiation
  pub end_time: Option<NaiveDateTime>,
  /// owner who initiated the run
  pub owner: String,
  /// description of the purpose of this run
  pub description: String,
  /// Stable external handle (UUIDv7, DB-generated) for referencing this specific run independently
  /// of its (corpus, service, start_time) coordinates. Immutable once assigned (Arm 3 / D8).
  pub public_id: uuid::Uuid,
}

#[derive(Debug, Serialize, Clone, Default)]
/// A JSON-friendly data structure, used for the frontend reports
pub struct RunMetadata {
  /// total tasks in run
  pub total: i32,
  /// invalid tasks in run
  pub invalid: i32,
  /// fatak tasks in run
  pub fatal: i32,
  /// error tasks in run
  pub error: i32,
  /// warning tasks in run
  pub warning: i32,
  /// no_problem tasks in run
  pub no_problem: i32,
  /// in_progress tasks in run
  pub in_progress: i32,
  /// start time of run, formatted for a report
  pub start_time: String,
  /// end time of run, formatted for a report
  pub end_time: String,
  /// initiator of the run
  pub owner: String,
  /// description of the run
  pub description: String,
}
impl RunMetadata {
  /// f32 type cast for the run frequency fields
  pub fn field_f32(&self, field: &str) -> f32 {
    let field_i32 = match field {
      "invalid" => self.invalid,
      "total" => self.total,
      "fatal" => self.fatal,
      "error" => self.error,
      "warning" => self.warning,
      "no_problem" => self.no_problem,
      "in_progress" => self.in_progress,
      // An unknown field is a programming error (callers pass fixed keys), but this feeds the
      // **public** `/history` chart — degrade to 0 rather than `panic!` on a request path
      // (robustness: no panic where a `Result`/default will do).
      _ => 0,
    };
    field_i32 as f32
  }
}

#[derive(Debug, Serialize, Clone)]
/// A JSON-friendly data structure, used for vega-lite Stack figures
/// https://vega.github.io/vega-lite/docs/stack.html
pub struct RunMetadataStack {
  /// unique per-run sequence key in this chart series (prevents Vega-Lite from collapsing
  /// runs that share the same displayed timestamp bucket into a 200%+ stacked bar)
  pub run_id: usize,
  /// true when this run still had unfinished tasks (`in_progress > 0`, including paused/blocked
  /// tasks folded from `total - terminal`) — lets the chart toggle intermediate runs on/off
  pub has_in_progress: bool,
  /// type of messages
  pub severity: String,
  /// raw severity index
  pub severity_numeric: i32,
  /// percent to total
  pub percent: f32,
  /// total number of jobs
  pub total: i32,
  /// start time of run, formatted for a report
  pub start_time: String,
  /// end time of run, formatted for a report
  pub end_time: String,
  /// initiator of the run
  pub owner: String,
  /// description of the run
  pub description: String,
}
impl RunMetadataStack {
  /// Transforms to a vega-lite Stack -near representation.
  ///
  /// Every included run receives a distinct `run_id` so the chart always plots one 100% column per
  /// run even when two runs start in the same minute (or same second, or an open run overlaps a
  /// closed run). Previously this only deduplicated exact second-precision `start_time` strings on
  /// closed runs while Vega bucketed x by `yearmonthdatehoursminutes`, causing same-minute runs
  /// (and open+closed collisions) to sum into a 200% bar.
  ///
  /// Any gap between `total` and `fatal + error + warning + no_problem + in_progress` (caused by
  /// `Blocked` / paused tasks that older `mark_completed` snapshots omitted from `in_progress`) is
  /// folded into `in_progress` so paused/partial historical runs still sum to 100% rather than
  /// rendering as short stubs, and are flagged via `has_in_progress` for the intermediate-run
  /// toggle.
  pub fn transform(runs_meta: &[RunMetadata]) -> Vec<RunMetadataStack> {
    let mut runs_meta_vega = Vec::new();
    let mut run_id: usize = 0;
    for run in runs_meta.iter() {
      // skip extension runs from Vega report, too noisy
      // Tip: rename the "description" field if you want the run included
      if run.description == "extending corpus with more entries" {
        continue;
      }
      let total = run.field_f32("total");
      // A run with no valid tasks (total 0 — all-invalid, or an open run before any completion) has
      // no success-rate to plot, and `field / 0.0` yields NaN/Inf which `serde_json` cannot encode.
      // Critically, that failure is on the WHOLE array — one such run would blank the *entire*
      // chart (the serialized payload falls back to empty) — so skip it rather than poison
      // the series.
      if total <= 0.0 {
        continue;
      }
      let terminal = run.fatal + run.error + run.warning + run.no_problem;
      let unaccounted = (run.total - terminal - run.in_progress).max(0);
      let effective_in_progress = run.in_progress + unaccounted;
      let has_in_progress = effective_in_progress > 0;
      for field in ["fatal", "error", "warning", "no_problem", "in_progress"].iter() {
        let count = if *field == "in_progress" {
          effective_in_progress as f32
        } else {
          run.field_f32(field)
        };
        runs_meta_vega.push(RunMetadataStack {
          run_id,
          has_in_progress,
          severity: (*field).to_string(),
          severity_numeric: TaskStatus::from_key(field).unwrap().raw(),
          percent: (100.0 * count) / total,
          total: run.total,
          start_time: run.start_time.clone(),
          end_time: run.end_time.clone(),
          owner: run.owner.clone(),
          description: run.description.clone(),
        })
      }
      run_id += 1;
    }
    runs_meta_vega
  }
}

#[derive(Insertable, Debug, Clone)]
#[diesel(table_name = historical_runs)]
/// A new task, to be inserted into `CorTeX`
pub struct NewHistoricalRun {
  /// id of the service owning this task
  pub service_id: i32,
  /// id of the corpus hosting this task
  pub corpus_id: i32,
  /// description of the purpose of this run
  pub description: String,
  /// owner who initiated the run
  pub owner: String,
}

impl CortexInsertable for NewHistoricalRun {
  fn create(&self, connection: &mut PgConnection) -> Result<usize, Error> {
    insert_into(historical_runs::table)
      .values(self)
      .execute(connection)
  }
}

impl HistoricalRun {
  /// Obtain all historical runs for a given `(Corpus, Service)` pair
  pub fn find_by(
    corpus: &Corpus,
    service: &Service,
    connection: &mut PgConnection,
  ) -> Result<Vec<HistoricalRun>, Error> {
    use crate::schema::historical_runs::dsl::{corpus_id, service_id, start_time};
    let runs: Vec<HistoricalRun> = historical_runs::table
      .filter(corpus_id.eq(corpus.id))
      .filter(service_id.eq(service.id))
      .order(start_time.desc())
      .get_results(connection)?;
    Ok(runs)
  }

  /// The most recent historical runs across **all** corpora/services, newest first — the
  /// system-wide run-management overview. Capped at `limit`.
  pub fn recent_all(
    connection: &mut PgConnection,
    limit: i64,
  ) -> Result<Vec<HistoricalRun>, Error> {
    Self::recent_filtered(connection, None, None, None, limit)
  }

  /// The most recent historical runs, newest first, optionally narrowed to a `corpus_id`,
  /// `service_id`, and/or exact `owner` — the filter-driven run-management overview. Capped at
  /// `limit`. Any combination of filters may be `None` (no constraint on that field).
  pub fn recent_filtered(
    connection: &mut PgConnection,
    corpus: Option<i32>,
    service: Option<i32>,
    owner: Option<&str>,
    limit: i64,
  ) -> Result<Vec<HistoricalRun>, Error> {
    use crate::schema::historical_runs::dsl;
    let mut query = dsl::historical_runs.into_boxed();
    if let Some(corpus) = corpus {
      query = query.filter(dsl::corpus_id.eq(corpus));
    }
    if let Some(service) = service {
      query = query.filter(dsl::service_id.eq(service));
    }
    if let Some(owner) = owner {
      query = query.filter(dsl::owner.eq(owner.to_string()));
    }
    query
      .order(dsl::start_time.desc())
      .limit(limit)
      .get_results(connection)
  }

  /// Obtain a currently ongoing run entry for a  `(Corpus, Service)` pair, if any
  pub fn find_current(
    corpus: &Corpus,
    service: &Service,
    connection: &mut PgConnection,
  ) -> Result<Option<HistoricalRun>, Error> {
    use crate::schema::historical_runs::dsl::{corpus_id, end_time, service_id};
    historical_runs::table
      .filter(corpus_id.eq(corpus.id))
      .filter(service_id.eq(service.id))
      .filter(end_time.is_null())
      .first(connection)
      .optional()
  }

  /// Mark this historical run as completed: freeze its live tallies and set `end_time`, as an
  /// **atomic compare-and-set** (`WHERE id = ? AND end_time IS NULL`). Exactly one caller can ever
  /// close a given run — even under duplicate finalize passes (a re-tried last task that lands
  /// twice) or, hypothetically, concurrent writers — because the open-row predicate lives in the
  /// UPDATE itself, not in a separate read. Returns `true` iff **this** call performed the close
  /// (the UPDATE matched the still-open row); `false` if the run was already closed (a no-op). That
  /// `true` is the safe edge to hang any run-completion side effect on: it can never double-fire.
  pub fn mark_completed(&self, connection: &mut PgConnection) -> Result<bool, Error> {
    use diesel::dsl::now;
    // Fast path: a run we already know is closed needs no tally recompute. The atomic UPDATE below
    // is the real guard — this only skips wasted work in the already-closed case.
    if self.end_time.is_some() {
      return Ok(false);
    }
    // Freeze the current statistics, then close — but the `end_time IS NULL` filter means a racing
    // (or duplicate) close matches zero rows and is a clean no-op, never a re-mark.
    let t = live_tally_fields(connection, self.corpus_id, self.service_id);
    let rows = update(
      historical_runs::table
        .filter(historical_runs::id.eq(self.id))
        .filter(historical_runs::end_time.is_null()),
    )
    .set((
      historical_runs::end_time.eq(now),
      historical_runs::total.eq(t.total),
      historical_runs::in_progress.eq(t.in_progress),
      historical_runs::invalid.eq(t.invalid),
      historical_runs::no_problem.eq(t.no_problem),
      historical_runs::warning.eq(t.warning),
      historical_runs::error.eq(t.error),
      historical_runs::fatal.eq(t.fatal),
    ))
    .execute(connection)?;
    Ok(rows == 1)
  }

  /// **Run-completion-on-drain.** Close the open historical run for a `(corpus, service)` pair the
  /// moment its work is exhausted — every task has reached a terminal severity, with nothing left
  /// `TODO`, in-flight (`Queued`), or `Blocked` on a prerequisite. Freezes the run's tallies and
  /// sets `end_time` (via [`Self::mark_completed`]), so a finished run stops reading as "ongoing"
  /// *immediately*, instead of only when the next rerun supersedes it (the lazy
  /// [`mark_new_run`](crate::backend::mark_new_run) path that left a run "ongoing" until the very
  /// minute the next run started). Returns `true` iff a run was actually closed.
  ///
  /// Idempotent and safe to call repeatedly from the dispatcher's finalize loop: a no-op when work
  /// still remains, when there is no open run (already closed, or never started), or for the
  /// bookkeeping services `init` (1) / `import` (2) — those are not user-facing conversion runs and
  /// are skipped.
  pub fn complete_if_drained(
    corpus: i32,
    service: i32,
    connection: &mut PgConnection,
  ) -> Result<bool, Error> {
    use crate::schema::historical_runs::dsl::{corpus_id, end_time, service_id};
    use crate::schema::tasks;
    // `init` (1) / `import` (2) are bookkeeping services, not conversion runs — no run to close.
    if service <= 2 {
      return Ok(false);
    }
    // Unfinished = anything OUTSIDE the terminal severity band [-5, -1]: `TODO` (0) and `Queued`
    // (> 0) still to run, plus `Blocked` (< -5) gated on a prerequisite service. While any of these
    // remain the run can still produce a result, so it is NOT drained. (Mirror of the raw status
    // mapping in `TaskStatus::from_raw`.)
    let unfinished: i64 = tasks::table
      .filter(tasks::corpus_id.eq(corpus))
      .filter(tasks::service_id.eq(service))
      .filter(tasks::status.ge(0).or(tasks::status.lt(-5)))
      .count()
      .get_result(connection)?;
    if unfinished > 0 {
      return Ok(false);
    }
    // Drained: freeze + close the pair's open run, if one is still open.
    let open: Option<HistoricalRun> = historical_runs::table
      .filter(corpus_id.eq(corpus))
      .filter(service_id.eq(service))
      .filter(end_time.is_null())
      .first(connection)
      .optional()?;
    // `mark_completed` is the atomic compare-and-set: it returns `true` only if THIS call closed
    // the run, so a duplicate drain pass (or a racing writer) that finds the row already closed
    // propagates as `false` here — never a second completion.
    match open {
      Some(run) => run.mark_completed(connection),
      None => Ok(false),
    }
  }

  /// Returns this run with its per-severity tallies reflecting **live** task state *when the run is
  /// still open* (`end_time` is `None`). A run only freezes its tallies at [`Self::mark_completed`]
  /// (i.e. when the next run supersedes it), so an open run's stored tallies are all zero;
  /// overlaying the current progress makes the in-progress run show its real state across the
  /// run-management surfaces — the "live + historical run state" north star — instead of a
  /// misleading row of zeros (most visible on the *current* run and the dashboard's "last run").
  /// A completed run is returned unchanged: its frozen snapshot is authoritative and this is a
  /// no-op (no extra query). Cost is one grouped `progress_report` per *open* run only.
  #[must_use]
  pub fn with_live_tallies(mut self, connection: &mut PgConnection) -> HistoricalRun {
    if self.end_time.is_none() {
      let t = live_tally_fields(connection, self.corpus_id, self.service_id);
      self.total = t.total;
      self.no_problem = t.no_problem;
      self.warning = t.warning;
      self.error = t.error;
      self.fatal = t.fatal;
      self.invalid = t.invalid;
      self.in_progress = t.in_progress;
    }
    self
  }

  /// Overlays live tallies onto every **open** run in `runs` using a **single** batched query,
  /// replacing the per-open-run [`with_live_tallies`](Self::with_live_tallies) N+1 that made the
  /// system-wide run overview cost one `progress_report` per open run (O(open runs) — a real drag
  /// when many corpora convert at once). Completed runs keep their frozen tallies untouched. Use
  /// this for any **multi-`(corpus, service)`** run list; a single-pair list (≤1 open run) can
  /// keep `with_live_tallies`.
  #[must_use]
  pub fn overlay_live_tallies(
    mut runs: Vec<HistoricalRun>,
    connection: &mut PgConnection,
  ) -> Vec<HistoricalRun> {
    let pairs: Vec<(i32, i32)> = runs
      .iter()
      .filter(|run| run.end_time.is_none())
      .map(|run| (run.corpus_id, run.service_id))
      .collect::<HashSet<_>>()
      .into_iter()
      .collect();
    if pairs.is_empty() {
      return runs; // no open runs → nothing live to overlay
    }
    let tallies = live_tally_fields_batch(connection, &pairs);
    for run in runs.iter_mut().filter(|run| run.end_time.is_none()) {
      if let Some(t) = tallies.get(&(run.corpus_id, run.service_id)) {
        run.total = t.total;
        run.no_problem = t.no_problem;
        run.warning = t.warning;
        run.error = t.error;
        run.fatal = t.fatal;
        run.invalid = t.invalid;
        run.in_progress = t.in_progress;
      }
    }
    runs
  }
}

/// The per-severity tallies of a `(corpus, service)` at a point in time.
#[derive(Default)]
struct RunTallies {
  total: i32,
  no_problem: i32,
  warning: i32,
  error: i32,
  fatal: i32,
  invalid: i32,
  in_progress: i32,
}

/// Computes the live per-severity tallies for a `(corpus, service)` from the **current** task
/// status distribution — the single source of truth shared by [`HistoricalRun::mark_completed`]
/// (which freezes it) and [`HistoricalRun::with_live_tallies`] (which overlays it on an open run),
/// so the in-progress numbers are identical to what gets frozen at completion. `in_progress` folds
/// every unfinished task (`todo` + `queued` + `blocked`, including paused runs) so that
/// `no_problem + warning + error + fatal + in_progress == total` always holds; `total` excludes
/// invalids (as `progress_report` does).
fn live_tally_fields(connection: &mut PgConnection, corpus_id: i32, service_id: i32) -> RunTallies {
  let report = progress_report(connection, corpus_id, service_id);
  let get = |key: &str| *report.get(key).unwrap_or(&0.0);
  RunTallies {
    total: get("total") as i32,
    no_problem: get("no_problem") as i32,
    warning: get("warning") as i32,
    error: get("error") as i32,
    fatal: get("fatal") as i32,
    invalid: get("invalid") as i32,
    in_progress: (get("queued") + get("todo") + get("blocked")) as i32,
  }
}

/// Live tallies for **several** `(corpus, service)` pairs in **one** grouped query — the batched
/// twin of [`live_tally_fields`], so overlaying live progress onto a list of open runs costs one DB
/// round-trip instead of one per run (the N+1 that made the system-wide run overview O(open runs);
/// see [`HistoricalRun::overlay_live_tallies`]). The `ANY` filters may select cross pairs that were
/// not requested; those are dropped via `wanted`, so the result is exact. Folds the status
/// distribution exactly as [`live_tally_fields`]/`progress_report` do (total excludes invalids;
/// `in_progress` = all unfinished `todo` + `queued` + `blocked` tasks).
fn live_tally_fields_batch(
  connection: &mut PgConnection,
  pairs: &[(i32, i32)],
) -> std::collections::HashMap<(i32, i32), RunTallies> {
  use crate::schema::tasks::dsl::{corpus_id, service_id, status, tasks};
  use diesel::dsl::sql;
  use diesel::sql_types::BigInt;
  let mut out: std::collections::HashMap<(i32, i32), RunTallies> = std::collections::HashMap::new();
  if pairs.is_empty() {
    return out;
  }
  let wanted: HashSet<(i32, i32)> = pairs.iter().copied().collect();
  let corpus_ids: Vec<i32> = wanted.iter().map(|(corpus, _)| *corpus).collect();
  let service_ids: Vec<i32> = wanted.iter().map(|(_, service)| *service).collect();
  // Raw `count(*)` (as `progress_report` does) sidesteps Diesel's aggregate/group-by type check
  // while staying parameterized everywhere else.
  let rows: Vec<(i32, i32, i32, i64)> = tasks
    .select((corpus_id, service_id, status, sql::<BigInt>("count(*)")))
    .filter(corpus_id.eq_any(&corpus_ids))
    .filter(service_id.eq_any(&service_ids))
    .group_by((corpus_id, service_id, status))
    .load(connection)
    .unwrap_or_default();
  for (corpus, service, raw_status, count) in rows {
    if !wanted.contains(&(corpus, service)) {
      continue; // an over-selected cross pair (ANY × ANY) we did not ask for
    }
    let count = count as i32;
    let tally = out.entry((corpus, service)).or_default();
    let task_status = TaskStatus::from_raw(raw_status);
    if task_status != TaskStatus::Invalid {
      tally.total += count; // total excludes only invalids (matches progress_report)
    }
    match task_status {
      TaskStatus::NoProblem => tally.no_problem += count,
      TaskStatus::Warning => tally.warning += count,
      TaskStatus::Error => tally.error += count,
      TaskStatus::Fatal => tally.fatal += count,
      TaskStatus::Invalid => tally.invalid += count,
      // unfinished work: TODO (0), any positive lease mark (Queued), and Blocked (< -5, e.g.
      // paused) all fold into in_progress so terminal + in_progress == total always holds.
      TaskStatus::TODO | TaskStatus::Blocked(_) => tally.in_progress += count,
      _ if raw_status > TaskStatus::TODO.raw() => tally.in_progress += count,
      _ => {},
    }
  }
  out
}

impl From<HistoricalRun> for RunMetadata {
  fn from(run: HistoricalRun) -> RunMetadata {
    let HistoricalRun {
      total,
      warning,
      error,
      no_problem,
      invalid,
      fatal,
      start_time,
      end_time,
      description,
      in_progress,
      owner,
      ..
    } = run;
    RunMetadata {
      total,
      invalid,
      fatal,
      warning,
      error,
      no_problem,
      in_progress,
      // Full RFC-3339 UTC timestamp, NOT date-only. The `/runs` Vega chart keys each bar by
      // `run_id` with a localized `start_time` label (upgrading colliding same-minute runs to
      // second precision + ordinal suffix so two runs never stack into a 200% bar).
      // Seconds-precision RFC-3339 matches RunDto's `iso_utc` rendering (zone-unambiguous).
      start_time: start_time
        .and_utc()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
      end_time: match end_time {
        Some(etime) => etime
          .and_utc()
          .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        None => String::new(),
      },
      owner,
      description,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::{RunMetadata, RunMetadataStack};

  /// A zero-total run (all-invalid, or an open run before any completion) must not blank the whole
  /// history chart: it is skipped (no `field / 0.0` NaN/Inf percents, which would fail `serde_json`
  /// on the *whole array* and empty the series), while runs with valid tasks still chart.
  #[test]
  fn transform_skips_zero_total_runs_so_one_doesnt_blank_the_chart() {
    let zero_total = RunMetadata {
      invalid: 5, // all-invalid → total 0 (the total excludes invalids)
      start_time: "2026-01-01 00:00:00".to_string(),
      end_time: "2026-01-01 01:00:00".to_string(),
      ..Default::default()
    };
    let real = RunMetadata {
      total: 4,
      warning: 1,
      no_problem: 3,
      start_time: "2026-01-02 00:00:00".to_string(),
      end_time: "2026-01-02 01:00:00".to_string(),
      ..Default::default()
    };
    let stack = RunMetadataStack::transform(&[zero_total, real]);
    assert!(!stack.is_empty(), "the valid run still charts");
    assert!(
      stack.iter().all(|row| row.percent.is_finite()),
      "no NaN/Inf percents — a zero-total run is skipped, never divided by zero"
    );
    assert!(
      serde_json::to_string(&stack).is_ok(),
      "the series serializes — the bug was serde failing on a NaN and blanking the chart"
    );
  }

  /// Two runs starting in the same minute (or even the same second, including an open run paired
  /// with a closed run) must each receive a distinct `run_id` and sum to 100% independently — so
  /// the chart never merges them into a 200% stacked column.
  #[test]
  fn transform_assigns_distinct_run_ids_to_same_minute_and_same_second_runs() {
    let runs = vec![
      // Open run sharing the exact same second as the closed run below.
      RunMetadata {
        total: 100,
        no_problem: 80,
        warning: 15,
        error: 4,
        fatal: 1,
        start_time: "2026-11-20T14:05:42Z".to_string(),
        end_time: String::new(),
        description: "open run".to_string(),
        ..Default::default()
      },
      // Closed run at the exact same second.
      RunMetadata {
        total: 100,
        no_problem: 75,
        warning: 15,
        error: 5,
        fatal: 5,
        start_time: "2026-11-20T14:05:42Z".to_string(),
        end_time: "2026-11-20T14:05:42Z".to_string(),
        description: "same-second closed run".to_string(),
        ..Default::default()
      },
      // Earlier closed run in the exact same minute (different seconds).
      RunMetadata {
        total: 100,
        no_problem: 70,
        warning: 20,
        error: 8,
        fatal: 2,
        start_time: "2026-11-20T14:05:10Z".to_string(),
        end_time: "2026-11-20T14:05:42Z".to_string(),
        description: "same-minute earlier run".to_string(),
        ..Default::default()
      },
    ];
    let stack = RunMetadataStack::transform(&runs);
    assert_eq!(
      stack.len(),
      15,
      "3 runs × 5 severities = 15 rows (none silently dropped)"
    );
    for id in 0..3usize {
      let run_rows: Vec<_> = stack.iter().filter(|row| row.run_id == id).collect();
      assert_eq!(run_rows.len(), 5, "run_id {id} has all 5 severity rows");
      let sum: f32 = run_rows.iter().map(|row| row.percent).sum();
      assert!(
        (sum - 100.0).abs() < 1e-4,
        "run_id {id} percentages sum to 100% (got {sum})"
      );
    }
  }

  /// A frozen run whose `total` exceeds `fatal + error + warning + no_problem + in_progress`
  /// (e.g. a paused run whose `Blocked` tasks were counted in `total` but omitted from
  /// `in_progress`, leaving only a ~10% stub bar) must fold the unaccounted remainder into
  /// `in_progress` so its bar still totals 100% and `has_in_progress` marks it intermediate.
  #[test]
  fn transform_folds_unaccounted_blocked_tasks_into_in_progress() {
    let paused_frozen = RunMetadata {
      total: 1000,
      no_problem: 70,
      warning: 20,
      error: 8,
      fatal: 2,
      in_progress: 0, // 900 Blocked tasks were omitted from in_progress when frozen
      start_time: "2026-10-04T12:00:00Z".to_string(),
      end_time: "2026-10-05T12:00:00Z".to_string(),
      description: "paused run".to_string(),
      ..Default::default()
    };
    let finished = RunMetadata {
      total: 1000,
      no_problem: 800,
      warning: 150,
      error: 40,
      fatal: 10,
      in_progress: 0,
      start_time: "2026-10-06T12:00:00Z".to_string(),
      end_time: "2026-10-07T12:00:00Z".to_string(),
      description: "finished run".to_string(),
      ..Default::default()
    };
    let stack = RunMetadataStack::transform(&[paused_frozen, finished]);

    let paused_rows: Vec<_> = stack.iter().filter(|r| r.run_id == 0).collect();
    assert!(
      paused_rows.iter().all(|r| r.has_in_progress),
      "paused run with unaccounted tasks is flagged as intermediate"
    );
    let paused_in_progress = paused_rows
      .iter()
      .find(|r| r.severity == "in_progress")
      .unwrap();
    assert!(
      (paused_in_progress.percent - 90.0).abs() < 1e-4,
      "900 unaccounted tasks fold into 90% in_progress (got {})",
      paused_in_progress.percent
    );
    let paused_sum: f32 = paused_rows.iter().map(|r| r.percent).sum();
    assert!(
      (paused_sum - 100.0).abs() < 1e-4,
      "paused run bar totals 100% instead of a 10% stub (got {paused_sum})"
    );

    let finished_rows: Vec<_> = stack.iter().filter(|r| r.run_id == 1).collect();
    assert!(
      finished_rows.iter().all(|r| !r.has_in_progress),
      "fully completed run is not flagged as intermediate"
    );
  }
}
