//! The nightly derived job as the server runs it (#1289, ADR-0022): one run over the ended
//! segments, one unit per Home, a session start always first.
//!
//! The facade reads, decides and writes one unit; only the server knows of session starts. So the
//! run goes in steps. Before each one it waits until no start is being read. A reading step runs
//! in a task of its own, which a start that arrives drops, and which is begun again after it. A
//! writing step is never interrupted: no start waits for the store's write lock (#1228).
//!
//! The server turns the job on with [`Scheduled`]: a run a day, and a listener of its own, on
//! loopback only, that asks for a run or a dry run, or decides a held proposal.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, ORIGIN};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use memory_engine::engine::MemoryEngine;
use memory_engine::error::{CycleError, MemoryError, Result};
use memory_engine::types::nightly::{
    Decision, HomeSignal, NightlyRun, NightlyTrigger, NoSummary, ProposalAct, RunNames, RunReport,
    RunUnit, SegmentWork,
};
use memory_engine::types::{Duration, Timestamp};
use tokio::net::TcpListener;
use tokio::task::{JoinError, JoinSet};
use tokio::time::MissedTickBehavior;

use crate::context::Shared;
use crate::home::Home;
use crate::lifecycle::error_class;
use crate::server::MemoryMcpServer;

/// How often the schedule reads the wall clock, so that a suspended host does not shift it.
const CLOCK_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
const DAY_SECONDS: i64 = 86_400;

/// Why a run ended before its end. It names at most a class of error, never a message, which may
/// quote a memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RunError {
    /// The stop holds the fence: the run takes no further step.
    #[error("the server is stopping")]
    Stopping,
    /// A step that is no unit's own failed, or a unit's failure could not be kept.
    #[error("the run failed: {0}")]
    Failed(&'static str),
}

/// How many times one reading step of the job is dropped for a session start before it runs
/// to its end (#1397).
const GIVES_WAY: u32 = 3;

/// The nightly job over one server's store, for its owner. Its clones share one run at a time.
#[derive(Clone)]
pub struct Nightly {
    engine: Arc<MemoryEngine>,
    /// The scope ID of the owner's `user:` scope.
    user: i64,
    /// The session starts being read.
    starts: Arc<Shared>,
    /// The server's shutdown fence.
    in_flight: Arc<tokio::sync::RwLock<()>>,
    running: Arc<tokio::sync::Mutex<()>>,
    /// The Home whose unit panics while it reads.
    #[cfg(test)]
    panics: Option<i64>,
}

impl Nightly {
    /// The job of `server`, whose owner's `user:` scope has the ID `user`.
    #[must_use]
    pub fn new(server: &MemoryMcpServer, user: i64) -> Self {
        Self {
            engine: Arc::clone(&server.engine),
            user,
            starts: Arc::clone(&server.context),
            in_flight: Arc::clone(&server.in_flight),
            running: Arc::default(),
            #[cfg(test)]
            panics: None,
        }
    }

    /// Run the job once; `None`, at once, when a run is in progress.
    ///
    /// The run takes the Homes of the ended segments it has not marked, and those whose last
    /// unit was full or failed, one unit each: the Home served last first, then the oldest work.
    /// A segment with a memory that waits for its vector is left for later and counted. A segment
    /// is marked with the last of its Homes, once all of them have run. A unit that errors or
    /// panics fails alone: its record says so, and the next run takes its Home again. A scope
    /// that is no Home of the owner is left out, and the run's last log line counts those. A
    /// `dry_run` writes nothing: its units have no ID.
    ///
    /// # Errors
    ///
    /// [`RunError::Stopping`] when the server is stopping; [`RunError::Failed`] when the store
    /// fails outside a unit, or cannot keep a unit's failure.
    pub async fn run_once(
        &self,
        trigger: NightlyTrigger,
        dry_run: bool,
    ) -> std::result::Result<Option<RunReport>, RunError> {
        let Ok(_running) = self.running.try_lock() else {
            return Ok(None);
        };
        let mut run = NightlyRun {
            run: Timestamp::now(),
            trigger,
            ended_at: None,
            waiting: 0,
        };
        if !dry_run {
            self.keep(run.clone()).await?;
        }

        let mut segments: Vec<SegmentWork> = Vec::new();
        let mut homes = BTreeSet::new();
        // The run's one listing: it takes exactly these segments. Their work is read session
        // by session, a session's events once for all its segments (#1397).
        let listed: Arc<[i64]> = self
            .read(|engine| async move { engine.pending_segments().await })
            .await?
            .into();
        let mut left: BTreeSet<i64> = listed.iter().copied().collect();
        while let Some(&id) = left.first() {
            let works = self
                .read(|engine| {
                    let listed = Arc::clone(&listed);
                    async move { engine.session_work(id, &listed).await }
                })
                .await?;
            // `id` leaves too, whatever the read returned: the loop ends.
            left.remove(&id);
            for work in works {
                left.remove(&work.segment);
                if work.waiting {
                    run.waiting += 1;
                } else {
                    homes.extend(work.homes.iter().copied());
                    segments.push(work);
                }
            }
        }
        // Session by session is not ID order: a report lists its segments as it always did.
        segments.sort_unstable_by_key(|work| work.segment);
        homes.extend(
            self.read(|engine| async move { engine.nightly_backlog().await })
                .await?,
        );

        let outside = self.outside(&homes).await?;
        let homes: Vec<i64> = homes.difference(&outside).copied().collect();
        let signals = self
            .read(|engine| {
                let homes = homes.clone();
                async move { engine.nightly_signals(&homes).await }
            })
            .await?;
        let order = ordered(&signals, &segments);

        let mut units = Vec::with_capacity(order.len());
        let mut failed = HashSet::new();
        for (place, &home) in order.iter().enumerate() {
            // A segment is finished by the last of its Homes in this order, once all have run.
            let later = &order[place + 1..];
            let finished = segments
                .iter()
                .filter(|s| s.homes.contains(&home))
                .filter(|s| !s.homes.iter().any(|h| later.contains(h)))
                .filter(|s| !s.homes.iter().any(|h| failed.contains(h)))
                .map(|s| (s.segment, s.no_summary))
                .collect();
            let unit = self.unit(home, run.run, finished, dry_run).await?;
            if unit.record.failed.is_some() {
                failed.insert(home);
            }
            units.push(unit);
        }

        run.ended_at = Some(Timestamp::now());
        if !dry_run {
            self.keep(run.clone()).await?;
        }
        tracing::info!(
            units = units.len(),
            failed = failed.len(),
            waiting = run.waiting,
            outside = outside.len(),
            dry_run,
            "the nightly run ended"
        );
        // The names are for display. The run is kept by now: it answers without them rather than
        // fail on their read. A stop still says so.
        let names = self
            .read(|engine| {
                let units = units.clone();
                async move { engine.nightly_names(&units).await }
            })
            .await;
        let names = match names {
            Ok(names) => names,
            Err(RunError::Stopping) => return Err(RunError::Stopping),
            Err(error) => {
                // The error names a class, never a message.
                tracing::warn!(%error, "the nightly run's names could not be read");
                RunNames::default()
            }
        };
        Ok(Some(RunReport { run, units, names }))
    }

    /// The scopes among `homes` that are no Home of the owner: no unit can ever run over one, so
    /// the run leaves them out and no segment waits for them.
    async fn outside(&self, homes: &BTreeSet<i64>) -> std::result::Result<BTreeSet<i64>, RunError> {
        let user = self.user;
        self.read(|engine| {
            let homes = homes.clone();
            async move {
                let mut outside = BTreeSet::new();
                for home in homes {
                    if let Err(MemoryError::Conflict(_)) = engine.visibility_class(home, user).await
                    {
                        outside.insert(home);
                    }
                }
                Ok(outside)
            }
        })
        .await
    }

    /// The unit of `home`: read and, unless `dry_run`, committed with the segments `finished`.
    /// Its failure, the home being no class of the owner's included, is its own record.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR-0022: the nightly job, the server's one caller of a unit"
    )]
    async fn unit(
        &self,
        home: i64,
        run: Timestamp,
        finished: Vec<(i64, Option<NoSummary>)>,
        dry_run: bool,
    ) -> std::result::Result<RunUnit, RunError> {
        let user = self.user;
        #[cfg(test)]
        let panics = self.panics;
        let done = async {
            let prepared = self
                .read(|engine| async move {
                    #[cfg(test)]
                    assert!(panics != Some(home), "the test's panic");
                    let class = engine.visibility_class(home, user).await?;
                    engine.prepare_unit(class, run).await
                })
                .await?;
            if dry_run {
                let record = prepared.finishing(&finished);
                return Ok(RunUnit { id: None, record });
            }
            self.write(|engine| async move { engine.commit_unit(&prepared, &finished).await })
                .await
        }
        .await;
        let Err(RunError::Failed(class)) = done else {
            return done;
        };
        tracing::warn!(home, class, "a nightly unit failed");
        if dry_run {
            let record = MemoryEngine::failed_unit(home, run, class);
            return Ok(RunUnit { id: None, record });
        }
        self.write(|engine| async move { engine.fail_unit(home, run, class).await })
            .await
    }

    async fn keep(&self, run: NightlyRun) -> std::result::Result<(), RunError> {
        self.write(|engine| async move { engine.keep_nightly_run(&run).await })
            .await
    }

    /// One reading step: begun while no session start is being read, dropped when one arrives
    /// and begun again after it. A dropped read stops its SQL (#1266). A stopping server begins
    /// none.
    ///
    /// A step gives way [`GIVES_WAY`] times: its next attempt still begins only while no start
    /// is being read, then runs to its end, so starts that keep arriving do not hold a step off
    /// for ever (#1397). A start that arrives meanwhile shares the read pool with it.
    async fn read<T, F>(
        &self,
        step: impl Fn(Arc<MemoryEngine>) -> F,
    ) -> std::result::Result<T, RunError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let mut dropped = 0;
        loop {
            self.starts.quiet().await;
            // A dry run writes nothing, so only this look at the fence ends it on a stop.
            if self.in_flight.try_read().is_err() {
                return Err(RunError::Stopping);
            }
            let mut task = tokio::spawn(step(Arc::clone(&self.engine)));
            let done = tokio::select! {
                done = &mut task => done,
                () = self.starts.arrival(), if dropped < GIVES_WAY => {
                    dropped += 1;
                    task.abort();
                    task.await
                }
            };
            match done {
                // Dropped for a start. A step that ended first keeps its result.
                Err(error) if error.is_cancelled() => {}
                done => return settled(done),
            }
        }
    }

    /// The owner's decision on one held proposal (#1396), as a writing step: begun while no
    /// session start is being read, never interrupted, under the shutdown fence. It keeps the
    /// engine's own error, which the route answers by kind, and does not wait for a run: a unit
    /// that rescores a memory retired meanwhile fails alone and is run again.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR-0022 §9: the operator route, the server's one caller of a decision"
    )]
    async fn decide(
        &self,
        unit: i64,
        position: usize,
        act: ProposalAct,
    ) -> std::result::Result<Result<Decision>, RunError> {
        self.starts.quiet().await;
        let fence = Arc::clone(&self.in_flight)
            .try_read_owned()
            .map_err(|_| RunError::Stopping)?;
        let engine = Arc::clone(&self.engine);
        let task = tokio::spawn(async move {
            let _fence = fence;
            engine.decide_proposal(unit, position, act).await
        });
        task.await.map_err(|_| RunError::Failed("panic"))
    }

    /// One writing step: begun while no session start is being read, and never interrupted. Its
    /// task holds the shutdown fence, so a stop waits for it.
    async fn write<T, F>(
        &self,
        step: impl FnOnce(Arc<MemoryEngine>) -> F,
    ) -> std::result::Result<T, RunError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        self.starts.quiet().await;
        let fence = Arc::clone(&self.in_flight)
            .try_read_owned()
            .map_err(|_| RunError::Stopping)?;
        let step = step(Arc::clone(&self.engine));
        let task = tokio::spawn(async move {
            let _fence = fence;
            step.await
        });
        settled(task.await)
    }
}

/// When the job runs each day: a minute of the day in UTC, kept as seconds after midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyTime(i64);

impl DailyTime {
    /// Accept `HH:MM`, from `00:00` to `23:59`, and nothing else.
    ///
    /// # Errors
    ///
    /// The reason `value` is no such time.
    ///
    /// # Examples
    ///
    /// ```
    /// use memory_engine_mcp::nightly::DailyTime;
    ///
    /// assert!(DailyTime::parse("23:59").is_ok());
    /// assert!(DailyTime::parse("24:00").is_err());
    /// ```
    pub fn parse(value: &str) -> std::result::Result<Self, String> {
        let two = |tens: u8, ones: u8| {
            (tens.is_ascii_digit() && ones.is_ascii_digit())
                .then(|| i64::from(tens - b'0') * 10 + i64::from(ones - b'0'))
        };
        if let [h1, h2, b':', m1, m2] = *value.as_bytes()
            && let Some(hour @ 0..24) = two(h1, h2)
            && let Some(minute @ 0..60) = two(m1, m2)
        {
            return Ok(Self(hour * 3_600 + minute * 60));
        }
        Err(format!(
            "a nightly time is HH:MM in UTC, from 00:00 to 23:59: {value:?}"
        ))
    }
}

/// The first `at` strictly after `now`.
fn next_run(now: Timestamp, at: DailyTime) -> Timestamp {
    let since = (now.timestamp() - at.0).rem_euclid(DAY_SECONDS);
    now.truncate_to_second() + Duration::seconds(DAY_SECONDS - since)
}

/// Run the job at every `at`, until the task is dropped. A time missed by a stop is not caught up.
async fn schedule(job: Nightly, at: DailyTime) {
    let mut ticks = tokio::time::interval(CLOCK_EVERY);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut next = next_run(Timestamp::now(), at);
    loop {
        ticks.tick().await;
        if Timestamp::now() < next {
            continue;
        }
        match job.run_once(NightlyTrigger::Schedule, false).await {
            // A run logs its own end.
            Ok(Some(_)) | Err(RunError::Stopping) => {}
            Ok(None) => {
                tracing::info!("a nightly run is in progress: the scheduled one is skipped");
            }
            Err(RunError::Failed(class)) => {
                tracing::warn!(class, "the scheduled nightly run failed");
            }
        }
        next = next_run(Timestamp::now(), at);
    }
}

/// The operator listener, bound to loopback: no other address can be asked for.
pub struct OperatorListener(TcpListener);

impl OperatorListener {
    /// Bind `port` on `127.0.0.1`.
    ///
    /// # Errors
    ///
    /// The I/O error of the bind.
    pub async fn bind(port: u16) -> std::io::Result<Self> {
        TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .map(Self)
    }

    /// The address bound.
    ///
    /// # Errors
    ///
    /// The I/O error of the socket.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

/// The job turned on: what [`http::serve`](crate::http::serve) runs beside the machines' routes.
pub struct Scheduled {
    job: Nightly,
    at: DailyTime,
    operator: OperatorListener,
    key: OperatorKey,
}

/// What a caller of the operator listener must send (#1396): 64 hex digits, drawn at each start
/// and published in a file of the server's user alone, beside the store. Holding it proves that
/// the caller could read that file; it says nothing of where a forwarded connection comes from.
#[derive(Clone)]
struct OperatorKey(Arc<str>);

impl OperatorKey {
    /// Draw a key and publish it at [`operator_key_path`](memory_engine::operator_key_path) of
    /// `db`. Whatever lies at that path goes first, a link included, and the file is created
    /// anew with mode 0600, so the key is written through no link and into no older file.
    fn publish(db: &Path) -> std::io::Result<Self> {
        use std::fmt::Write as _;
        use std::io::Write as _;

        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| std::io::Error::other(error.to_string()))?;
        let mut key = String::with_capacity(64);
        for byte in bytes {
            // Writing to a `String` cannot fail.
            let _ = write!(key, "{byte:02x}");
        }
        let path = memory_engine::operator_key_path(db)?;
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        writeln!(file, "{key}")?;
        Ok(Self(key.into()))
    }

    /// Whether `request` carries this key as its bearer token, compared in constant time.
    fn opens(&self, request: &Request) -> bool {
        use subtle::ConstantTimeEq as _;

        let sent = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        sent.is_some_and(|sent| bool::from(sent.as_bytes().ct_eq(self.0.as_bytes())))
    }
}

impl Scheduled {
    /// The job of `server`, run every day at `at` and on request through `operator`. It creates
    /// the owner's `user:` scope, which a unit's visibility class needs, and publishes the
    /// operator key beside the store at `db`. Call it under the store lock: one server owns
    /// the key file.
    ///
    /// # Errors
    ///
    /// [`RunError::Failed`] when the scope cannot be created or the key cannot be published.
    pub async fn new(
        server: &MemoryMcpServer,
        at: DailyTime,
        operator: OperatorListener,
        db: &Path,
    ) -> std::result::Result<Self, RunError> {
        let key = OperatorKey::publish(db).map_err(|error| {
            tracing::error!(kind = ?error.kind(), "the operator key cannot be published");
            RunError::Failed("operator_key")
        })?;
        let user = server
            .engine
            .ensure_scope_path(&Home::User.path(&server.user))
            .await
            .map_err(|error| RunError::Failed(error_class(&error)))?;
        Ok(Self {
            job: Nightly::new(server, user),
            at,
            operator,
            key,
        })
    }

    /// Spawn the schedule and the operator listener's server into `tasks`: they stop with it.
    pub(crate) fn spawn(self, tasks: &mut JoinSet<()>) {
        tasks.spawn(schedule(self.job.clone(), self.at));
        let serving = axum::serve(self.operator.0, operator_router(self.job, self.key));
        tasks.spawn(async move {
            // It retries a socket error itself and never returns.
            let _ = serving.await;
        });
    }
}

/// The operator listener's routes (a run and a dry run, #1289; the three decisions, #1396),
/// with no body and no state but the job. Every
/// path asks for the [`OperatorKey`] (#1396): with host networking any local process reaches a
/// loopback port, whatever the store's file allows it. A machine's token opens nothing here.
fn operator_router(job: Nightly, key: OperatorKey) -> Router {
    Router::new()
        .route(
            "/nightly/run",
            post(|State(job), _: Bytes| requested(job, false)),
        )
        .route(
            "/nightly/dry-run",
            post(|State(job), _: Bytes| requested(job, true)),
        )
        .route("/nightly/{act}/{unit}/{position}", post(decided))
        .with_state(job)
        .layer(DefaultBodyLimit::max(0))
        // Last on purpose: it runs before anything else does.
        .layer(from_fn_with_state(key, owner_only))
}

/// A browser names the page that makes it post, so no web page can start a run; then the
/// caller must hold the store's key.
async fn owner_only(State(key): State<OperatorKey>, request: Request, next: Next) -> Response {
    if request.headers().contains_key(ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !key.opens(&request) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

/// The owner's decision on the proposal at `unit`/`position` (#1396): `apply`, `reject` or
/// `revert`. 200 with the decision; 404 for another word or an empty address; 409 with the
/// refusal's sentence, which holds IDs and fixed words only; 503 while stopping; 500 with the
/// class of any other error. After a 500 of class `index_inconsistent` the decision is kept.
async fn decided(
    State(job): State<Nightly>,
    UrlPath((act, unit, position)): UrlPath<(String, i64, usize)>,
    _: Bytes,
) -> Response {
    let act = match act.as_str() {
        "apply" => ProposalAct::Apply,
        "reject" => ProposalAct::Reject,
        "revert" => ProposalAct::Revert,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match job.decide(unit, position, act).await {
        Ok(Ok(decision)) => serde_json::to_string(&decision).map_or_else(
            |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            |body| ([(CONTENT_TYPE, "application/json")], body).into_response(),
        ),
        Ok(Err(MemoryError::NotFound(_))) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(MemoryError::Cycle(CycleError::Proposal(refusal)))) => {
            (StatusCode::CONFLICT, refusal.to_string()).into_response()
        }
        Ok(Err(MemoryError::IndexInconsistent { .. })) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "index_inconsistent: the decision is recorded; the vector index or the graph did not \
             follow: restart the server, which loads both again",
        )
            .into_response(),
        Ok(Err(error)) => (StatusCode::INTERNAL_SERVER_ERROR, error_class(&error)).into_response(),
        Err(RunError::Stopping) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(RunError::Failed(class)) => (StatusCode::INTERNAL_SERVER_ERROR, class).into_response(),
    }
}

/// Run the job as asked and answer with its report. The run is a task of its own: a caller that
/// hangs up cancels nothing.
async fn requested(job: Nightly, dry_run: bool) -> Response {
    let run = tokio::spawn(async move {
        let done = job.run_once(NightlyTrigger::Request, dry_run).await;
        // Logged here: the caller may be gone.
        if let Err(RunError::Failed(class)) = done {
            tracing::warn!(class, "a requested nightly run failed");
        }
        done
    });
    match run.await.unwrap_or(Err(RunError::Failed("panic"))) {
        Ok(Some(report)) => serde_json::to_string(&report).map_or_else(
            |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            |body| ([(CONTENT_TYPE, "application/json")], body).into_response(),
        ),
        Ok(None) => StatusCode::CONFLICT.into_response(),
        Err(RunError::Stopping) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(RunError::Failed(class)) => (StatusCode::INTERNAL_SERVER_ERROR, class).into_response(),
    }
}

/// The order a run takes its Homes in (ADR-0022 §7), which matters when it cannot finish.
///
/// First the Homes whose memories a session start was served most recently, those never served
/// last; then the Home with the oldest segment of this run, by the segment's start key, a Home
/// that is here only for its backlog last; then a Home that holds a how-to note still to read;
/// then the scope ID, so the order is total.
fn ordered(signals: &[HomeSignal], segments: &[SegmentWork]) -> Vec<i64> {
    let oldest = |home: i64| {
        segments
            .iter()
            .filter(|s| s.homes.contains(&home))
            .map(|s| s.start.as_str())
            .min()
    };
    let mut homes: Vec<&HomeSignal> = signals.iter().collect();
    homes.sort_by(|a, b| {
        b.served_at
            .cmp(&a.served_at)
            .then_with(|| match (oldest(a.home), oldest(b.home)) {
                (Some(a), Some(b)) => a.cmp(b),
                (a, b) => b.is_some().cmp(&a.is_some()),
            })
            .then_with(|| b.how_to.cmp(&a.how_to))
            .then_with(|| a.home.cmp(&b.home))
    });
    homes.iter().map(|signal| signal.home).collect()
}

/// A step's result, its error reduced to its class. The run begins a step it dropped again, so
/// a task that did not return panicked.
fn settled<T>(done: std::result::Result<Result<T>, JoinError>) -> std::result::Result<T, RunError> {
    done.map_or(Err(RunError::Failed("panic")), |result| {
        result.map_err(|error| RunError::Failed(error_class(&error)))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use memory_engine::types::lifecycle::{Actor, Content, Delivery, NeutralRecord};
    use memory_engine::types::nightly::{RunNames, SegmentName};
    use memory_engine::types::{AddFactOptions, AddFactRequest, FactType};
    use memory_engine::{CycleDelta, EmbeddingFingerprint, read_last_nightly};
    use serde_json::json;

    use super::*;
    use crate::context::Claim;
    use crate::home::User;

    const DIM: usize = 4;
    const USER: &str = "user:alice";
    const P: &str = "user:alice/project:p";
    const Q: &str = "user:alice/project:q";
    /// What a run has written: its units and its last-run value.
    const WRITTEN: &str = "SELECT (SELECT COUNT(*) FROM nightly_units)
                                + (SELECT COUNT(*) FROM config WHERE key = 'nightly_last_run')";

    struct Store {
        dir: tempfile::TempDir,
        db: PathBuf,
        server: MemoryMcpServer,
        job: Nightly,
    }

    impl Store {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("memory.db");
            let engine = Arc::new(MemoryEngine::builder(DIM).path(&db).build().unwrap());
            let user = engine.ensure_scope_path(USER).await.unwrap();
            for path in [P, Q] {
                engine.ensure_scope_path(path).await.unwrap();
            }
            let server = MemoryMcpServer::new(engine, None, User::parse("alice").unwrap());
            let job = Nightly::new(&server, user);
            Self {
                dir,
                db,
                server,
                job,
            }
        }

        fn engine(&self) -> &MemoryEngine {
            &self.server.engine
        }

        fn scope(&self, path: &str) -> i64 {
            self.engine().resolve_scope_path(path).unwrap()
        }

        /// A captured memory at `home`.
        async fn add(&self, home: &str, content: &str) -> i64 {
            let request = AddFactRequest {
                content: content.into(),
                fact_type: FactType::Semantic,
                source_event_id: None,
                scope: Some(home.into()),
                opts: Some(AddFactOptions {
                    metadata: Some(json!({ "capture": "final_message" })),
                    ..AddFactOptions::default()
                }),
            };
            let declared = EmbeddingFingerprint::new("mock", "test", DIM);
            self.engine()
                .add_fact_precomputed(&request, vec![1.0, 0.0, 0.0, 0.0], &declared, None)
                .await
                .unwrap()
        }

        /// The main agent's prompt at `home`, `secs` into the session `session`.
        async fn prompt(&self, home: &str, session: &str, secs: i64) {
            let text = Some("go".into());
            self.event(home, session, secs, Content::Prompt { text })
                .await;
        }

        /// One event of the main agent at `home`, `secs` into the session `session`.
        async fn event(&self, home: &str, session: &str, secs: i64, content: Content) {
            let at = Timestamp::from_ymd_hms(2026, 11, 21, 9, 0, 0).unwrap()
                + memory_engine::types::Duration::seconds(secs);
            let delivery = Delivery {
                machine: "laptop".into(),
                event_id: format!("{session}-{secs}"),
                time: at,
                seq: 1,
                harness: "claude-code".into(),
                client_version: "1.0.0".into(),
                body_sha256: [0; 32],
                body_size: 100,
                received_at: at,
                home: home.into(),
                provenance: json!({ "facts": {}, "dropped": {}, "key": null, "rules": 1 }),
            };
            let record = NeutralRecord {
                session_id: session.into(),
                actor: Actor::Main,
                cwd: None,
                harness_version: None,
                content,
            };
            self.engine()
                .record_lifecycle_event(&delivery, Ok(record), &[])
                .await
                .unwrap();
        }

        /// End every session still open and return the segments that wait for the job.
        async fn end_sessions(&self) -> Vec<i64> {
            let later = Timestamp::from_ymd_hms(2026, 11, 22, 9, 0, 0).unwrap();
            self.engine().end_idle_segments(later).await.unwrap();
            self.pending().await
        }

        /// One memory and one ended segment at `home`: the segment's ID.
        async fn worked(&self, home: &str) -> i64 {
            self.add(home, &format!("a note of {home}")).await;
            self.prompt(home, home, 0).await;
            *self.end_sessions().await.last().unwrap()
        }

        async fn pending(&self) -> Vec<i64> {
            self.engine().pending_segments().await.unwrap()
        }

        async fn run(&self) -> RunReport {
            ran(&self.job, false).await
        }

        fn connection(&self) -> rusqlite::Connection {
            rusqlite::Connection::open(&self.db).unwrap()
        }

        fn number(&self, sql: &str) -> i64 {
            self.connection().query_row(sql, [], |r| r.get(0)).unwrap()
        }

        fn sql(&self, sql: &str) {
            self.connection().execute_batch(sql).unwrap();
        }

        /// Make the store refuse the commit of a unit of `home`, not the record of its failure.
        fn refuse_commit(&self, home: i64) {
            self.sql(&format!(
                "CREATE TRIGGER refuse_unit BEFORE INSERT ON nightly_units
                  WHEN NEW.home = {home} AND json_extract(NEW.report, '$.failed') IS NULL
                  BEGIN SELECT RAISE(ABORT, 'refused by the test'); END;"
            ));
        }

        /// Every file of the store but SQLite's `-shm`, the index of its log, which reading
        /// rewrites.
        fn bytes(&self) -> Vec<(String, Vec<u8>)> {
            let mut files: Vec<_> = std::fs::read_dir(self.dir.path())
                .unwrap()
                .map(std::result::Result::unwrap)
                .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
                .filter(|(name, _)| !name.ends_with("-shm"))
                .map(|(name, path)| (name, std::fs::read(path).unwrap()))
                .collect();
            files.sort();
            files
        }
    }

    async fn ran(job: &Nightly, dry_run: bool) -> RunReport {
        job.run_once(NightlyTrigger::Request, dry_run)
            .await
            .unwrap()
            .expect("no run is in progress")
    }

    fn unit(report: &RunReport, home: i64) -> &RunUnit {
        report
            .units
            .iter()
            .find(|u| u.record.home == home)
            .unwrap_or_else(|| panic!("no unit of {home}: {report:?}"))
    }

    /// Each unit's Home and the class of what failed it, in run order.
    fn outcomes(report: &RunReport) -> Vec<(i64, Option<&str>)> {
        report
            .units
            .iter()
            .map(|u| (u.record.home, u.record.failed.as_deref()))
            .collect()
    }

    #[tokio::test]
    async fn no_step_begins_while_a_start_is_read() {
        let store = Store::new().await;
        store.worked(P).await;
        let starts = Arc::clone(&store.server.context);
        let claim = Claim::take(&starts, ("laptop".into(), "start".into())).unwrap();
        let job = store.job.clone();
        let run = tokio::spawn(async move { job.run_once(NightlyTrigger::Request, false).await });
        // Until the run waits for the starts, or writes without having looked at them.
        while starts.watchers() == 0 && store.number(WRITTEN) == 0 && !run.is_finished() {
            tokio::task::yield_now().await;
        }
        assert_eq!(store.number(WRITTEN), 0);
        assert!(!run.is_finished());
        // One run at a time: a second one neither starts nor waits.
        let second = store.job.run_once(NightlyTrigger::Schedule, false).await;
        assert_eq!(second, Ok(None));

        drop(claim);
        let report = run.await.unwrap().unwrap().unwrap();
        assert_eq!(report.units.len(), 1);
        assert_eq!(store.number("SELECT COUNT(*) FROM nightly_units"), 1);
    }

    /// The owner's decision waits for a start as a run's steps do: `nightly apply --copies` asks
    /// for many in a row (#1429).
    #[tokio::test]
    async fn no_decision_is_made_while_a_start_is_read() {
        let store = Store::new().await;
        for text in ["the port is 8080", "The  port is\n8080"] {
            store.add(P, text).await;
        }
        let home = store.scope(P);
        let failed = store.engine().fail_unit(home, Timestamp::now(), "storage");
        failed.await.unwrap();
        let run = store.job.run_once(NightlyTrigger::Request, false).await;
        let unit = &run.unwrap().unwrap().units[0];
        assert_eq!(unit.record.held.len(), 1);
        let unit = unit.id.unwrap();

        let decisions = "SELECT COUNT(*) FROM nightly_decisions";
        let starts = Arc::clone(&store.server.context);
        let claim = Claim::take(&starts, ("laptop".into(), "start".into())).unwrap();
        let job = store.job.clone();
        let apply = tokio::spawn(async move { job.decide(unit, 0, ProposalAct::Apply).await });
        while starts.watchers() == 0 && store.number(decisions) == 0 && !apply.is_finished() {
            tokio::task::yield_now().await;
        }
        assert_eq!(store.number(decisions), 0);
        assert!(!apply.is_finished());

        drop(claim);
        let applied = apply.await.unwrap().unwrap().unwrap();
        assert_eq!(applied.state(), "applied");
    }

    /// #1397: a step that a session start interrupts at every attempt gives way three times,
    /// then runs to its end, and a start is still taken and released meanwhile.
    #[tokio::test]
    async fn a_read_that_starts_keep_interrupting_still_ends() {
        let store = Store::new().await;
        let starts = Arc::clone(&store.server.context);
        let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let step = |_: Arc<MemoryEngine>| {
            let (starts, attempts) = (Arc::clone(&starts), Arc::clone(&attempts));
            async move {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(attempt < 100, "the step is begun again without end");
                // A session start arrives during every attempt, the last included.
                let key = ("laptop".to_owned(), format!("start-{attempt}"));
                let claim = Claim::take(&starts, key).expect("a start of its own");
                tokio::time::sleep(Duration::from_millis(50)).await;
                drop(claim);
                Ok(attempt)
            }
        };

        let done = tokio::time::timeout(Duration::from_secs(30), store.job.read(step)).await;

        assert_eq!(done.expect("the read ended").unwrap(), GIVES_WAY);
    }

    /// #1397: the work is read session by session, and a report still lists its segments in ID
    /// order, each once.
    #[tokio::test]
    async fn a_report_lists_each_segment_once_in_id_order() {
        let store = Store::new().await;
        store.add(P, "a note").await;
        // Two sessions, each cut in two by a gap: their segments' IDs interleave.
        for secs in [0, 7_200] {
            for session in ["a", "b"] {
                store.prompt(P, session, secs).await;
            }
        }
        let pending = store.end_sessions().await;
        assert_eq!(pending.len(), 4, "two segments a session");

        let report = store.run().await;

        let home = store.scope(P);
        assert_eq!(unit(&report, home).record.segments, pending);
    }

    /// The step of a read is not called while a session start is being read, whatever the
    /// number of its attempts (#1397 bounds them), and is called once the start is served.
    #[tokio::test]
    async fn a_read_waits_for_a_start_before_each_attempt() {
        let store = Store::new().await;
        let starts = Arc::clone(&store.server.context);
        let called = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let step = |_: Arc<MemoryEngine>| {
            let called = Arc::clone(&called);
            async move {
                called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        };
        let claim = Claim::take(&starts, ("laptop".into(), "start".into())).unwrap();
        let held = tokio::time::timeout(Duration::from_millis(200), store.job.read(step)).await;
        assert!(held.is_err(), "the read waits for the start");
        assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 0);

        drop(claim);
        store.job.read(step).await.unwrap();
        assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn no_read_begins_while_a_start_is_read() {
        let store = Store::new().await;
        store.worked(P).await;
        let starts = Arc::clone(&store.server.context);
        // Polled by hand: the start arrives after the run's first write landed and before the
        // run goes on to its first read.
        let mut run = std::pin::pin!(store.job.run_once(NightlyTrigger::Request, false));
        let hung = std::time::Instant::now() + Duration::from_secs(60);
        tokio::select! {
            biased;
            done = &mut run => panic!("the run ended: {done:?}"),
            () = std::future::ready(()) => {}
        }
        while store.number(WRITTEN) == 0 {
            assert!(std::time::Instant::now() < hung, "the run never wrote");
            tokio::task::yield_now().await;
        }
        let claim = Claim::take(&starts, ("laptop".into(), "start".into())).unwrap();
        // A run that waits for the start parks on its count; one that reads regardless has its
        // read dropped and begins it again without end.
        while starts.watchers() == 0 {
            assert!(
                std::time::Instant::now() < hung,
                "the run never waited for the start"
            );
            tokio::select! {
                biased;
                done = &mut run => panic!("the run ended: {done:?}"),
                () = std::future::ready(()) => {}
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(store.number("SELECT COUNT(*) FROM nightly_units"), 0);

        drop(claim);
        let report = run.await.unwrap().unwrap();
        assert_eq!(report.units.len(), 1);
        assert_eq!(store.number("SELECT COUNT(*) FROM nightly_units"), 1);
    }

    #[tokio::test]
    async fn a_repeated_read_does_not_hold_the_job() {
        let store = Store::new().await;
        let starts = Arc::clone(&store.server.context);
        let key = || ("laptop".to_owned(), "start".to_owned());
        let quiet = || tokio::time::timeout(Duration::ZERO, starts.quiet());
        let first = Claim::take(&starts, key()).unwrap();
        assert!(Claim::take(&starts, key()).is_none(), "a repeated read");
        assert!(quiet().await.is_err(), "the first read is still being read");
        drop(first);
        assert!(quiet().await.is_ok(), "no start is being read");
    }

    #[tokio::test]
    async fn a_unit_that_errors_or_panics_fails_alone() {
        let store = Store::new().await;
        let in_p = store.worked(P).await;
        let in_q = store.worked(Q).await;
        let (p, q) = (store.scope(P), store.scope(Q));
        let marked = "SELECT COUNT(*) FROM facts
                       WHERE json_type(metadata, '$.dream_cycle') IS NOT NULL";

        store.refuse_commit(p);
        let report = store.run().await;
        assert_eq!(outcomes(&report), [(p, Some("storage")), (q, None)]);
        assert_eq!(unit(&report, q).record.segments, [in_q]);
        assert_eq!(store.pending().await, [in_p]);
        assert_eq!(store.number(marked), 1, "the memory of Q alone");
        let read = read_last_nightly(&store.db).unwrap();
        assert_eq!(read, Some(report), "the failure is kept as answered");

        store.sql("DROP TRIGGER refuse_unit");
        let mut panicking = store.job.clone();
        panicking.panics = Some(p);
        let report = ran(&panicking, false).await;
        assert_eq!(outcomes(&report), [(p, Some("panic"))]);
        assert_eq!(store.pending().await, [in_p]);

        let report = store.run().await;
        assert_eq!(outcomes(&report), [(p, None)]);
        assert_eq!(unit(&report, p).record.segments, [in_p]);
        assert_eq!(store.pending().await, [0_i64; 0]);
        assert_eq!(store.number(marked), 2);
    }

    #[tokio::test]
    async fn a_scope_that_is_no_home_never_runs_and_holds_no_segment() {
        let store = Store::new().await;
        let nested = "user:alice/project:p/session:old";
        store.engine().ensure_scope_path(nested).await.unwrap();
        store.prompt(nested, "alone", 0).await;
        let alone = store.end_sessions().await;
        store.prompt(P, "both", 0).await;
        store.prompt(nested, "both", 60).await;
        let both = *store.end_sessions().await.last().unwrap();
        let (p, nested) = (store.scope(P), store.scope(nested));
        // What an earlier version kept of it.
        store
            .engine()
            .fail_unit(nested, Timestamp::now(), "conflict")
            .await
            .unwrap();

        let dry = ran(&store.job, true).await;
        let (first, second) = (store.run().await, store.run().await);
        assert_eq!(
            [&dry, &first, &second].map(outcomes),
            [vec![(p, None)], vec![(p, None)], vec![]]
        );
        assert_eq!(unit(&first, p).record.segments, [both]);
        assert_eq!(store.pending().await, alone);
        assert_eq!(store.number("SELECT COUNT(*) FROM nightly_units"), 2);
    }

    #[tokio::test]
    async fn a_segment_of_two_homes_is_marked_when_both_ran() {
        let store = Store::new().await;
        // One session working in P, with a turn filed at the user level.
        store.prompt(P, "s", 0).await;
        store.prompt(USER, "s", 60).await;
        let segment = store.end_sessions().await;
        assert_eq!(segment.len(), 1);
        let (user, p) = (store.scope(USER), store.scope(P));
        assert!(user < p, "the order the Homes run in");

        for failing in [user, p] {
            store.refuse_commit(failing);
            let report = store.run().await;
            assert_eq!(report.units.len(), 2);
            assert!(
                report.units.iter().all(|u| u.record.segments == [0_i64; 0]),
                "{report:?}"
            );
            assert_eq!(store.pending().await, segment);
            store.sql("DROP TRIGGER refuse_unit");
        }

        let report = store.run().await;
        assert_eq!(unit(&report, user).record.segments, [0_i64; 0]);
        assert_eq!(unit(&report, p).record.segments, segment);
        assert_eq!(store.pending().await, [0_i64; 0]);
    }

    /// #1366: the four keys of the order, each told apart from the next.
    #[test]
    fn the_homes_of_a_run_are_ordered() {
        use memory_engine::types::lifecycle::OrderKey;

        let at = |day: u8| Some(Timestamp::from_ymd_hms(2026, 12, day, 8, 0, 0).unwrap());
        let signal = |home, served_at, how_to| HomeSignal {
            home,
            served_at,
            how_to,
        };
        // A segment's ID is no age: segment 1 started after segment 2, and the keys differ
        // where text and number would not agree (seq 10 after seq 9).
        let key = |seq| {
            OrderKey {
                time: Timestamp::from_ymd_hms(2026, 11, 21, 9, 0, 0).unwrap(),
                seq,
                event_id: "e".into(),
            }
            .to_text()
        };
        let segment = |segment, start: String, homes: &[i64]| SegmentWork {
            segment,
            start,
            homes: homes.to_vec(),
            waiting: false,
            no_summary: None,
        };
        let segments = [segment(1, key(10), &[14, 15]), segment(2, key(9), &[13])];
        let signals = [
            signal(10, at(1), false),
            signal(11, at(2), false),
            signal(12, None, true),
            signal(13, None, false),
            signal(14, None, false),
            signal(15, None, true),
            signal(16, None, false),
            signal(17, None, true),
        ];
        // Served last first; then the oldest segment; among the Homes of one segment the
        // how-to note; the Homes here only for their backlog last, the how-to note first.
        assert_eq!(
            ordered(&signals, &segments),
            [11, 10, 13, 15, 14, 12, 17, 16]
        );
    }

    /// A session start served a memory of `home` at `day` of December.
    fn serve(store: &Store, fact: i64, day: u8) {
        store.sql(&format!(
            "INSERT INTO recall_injections
                 (machine, event_id, session_id, start_key, read_at, duration_ms, settings,
                  candidates, items, block_bytes, status)
             VALUES ('laptop', 'start-{fact}-{day}', 's', 'k', '2026-12-{day:02}T08:00:00.000000Z',
                     1, '{{}}', '[]', json_array(json_object('fact', {fact})), 0, 'memory: OK')"
        ));
    }

    #[tokio::test]
    async fn a_run_takes_the_home_served_last_first() {
        let store = Store::new().await;
        store.worked(USER).await;
        let p = store.add(P, "a note of p").await;
        let q = store.add(Q, "a note of q").await;
        store.prompt(P, "in-p", 0).await;
        store.prompt(Q, "in-q", 0).await;
        store.end_sessions().await;
        serve(&store, p, 1);
        serve(&store, q, 2);
        serve(&store, p, 3);

        let report = store.run().await;
        let (user, p, q) = (store.scope(USER), store.scope(P), store.scope(Q));
        assert_eq!(
            outcomes(&report),
            [(p, None), (q, None), (user, None)],
            "{report:?}"
        );
    }

    #[tokio::test]
    async fn a_segment_of_two_homes_is_marked_by_the_later_one_in_the_run_order() {
        let store = Store::new().await;
        store.prompt(P, "s", 0).await;
        store.prompt(USER, "s", 60).await;
        let segment = store.end_sessions().await;
        assert_eq!(segment.len(), 1);
        let note = store.add(P, "a note of p").await;
        serve(&store, note, 1);
        let (user, p) = (store.scope(USER), store.scope(P));
        assert!(user < p, "the scope order is the other way");

        for failing in [user, p] {
            store.refuse_commit(failing);
            let report = store.run().await;
            assert_eq!(outcomes(&report).len(), 2);
            assert!(
                report.units.iter().all(|u| u.record.segments == [0_i64; 0]),
                "{report:?}"
            );
            assert_eq!(store.pending().await, segment);
            store.sql("DROP TRIGGER refuse_unit");
        }

        // P was served, so it runs first, and the user's Home, the later one, marks the segment.
        let report = store.run().await;
        let order: Vec<i64> = report.units.iter().map(|u| u.record.home).collect();
        assert_eq!(order, [p, user]);
        assert_eq!(unit(&report, p).record.segments, [0_i64; 0]);
        assert_eq!(unit(&report, user).record.segments, segment);
        assert_eq!(store.pending().await, [0_i64; 0]);
    }

    #[tokio::test]
    async fn a_report_names_its_homes_and_the_segments_without_a_summary() {
        let store = Store::new().await;
        store.prompt(P, "s", 0).await;
        // A session that only started calls for no summary: its segment is not named.
        let started = Content::SessionStart { source: None };
        store.event(P, "quiet", 0, started).await;
        let segments = store.end_sessions().await;
        assert_eq!(segments.len(), 2);
        let laptop = SegmentName {
            machine: "laptop".into(),
            session_id: "s".into(),
            number: 1,
        };
        let expected = RunNames {
            homes: BTreeMap::from([(store.scope(P), P.to_owned())]),
            segments: BTreeMap::from([(segments[0], laptop)]),
        };

        assert_eq!(ran(&store.job, true).await.names, expected, "dry");
        let report = store.run().await;
        assert_eq!(report.units[0].record.segments, segments);
        assert_eq!(report.names, expected);
    }

    #[tokio::test]
    async fn a_second_run_does_nothing_more() {
        let store = Store::new().await;
        store.add(P, "a note").await;
        store.prompt(P, "s", 0).await;
        store.prompt(P, "s", 600).await;
        let segment = store.end_sessions().await;
        let first = store.run().await;
        assert_eq!(first.units[0].record.segments, segment);

        assert_eq!(store.run().await.units.len(), 0);
        // A late event inside the segment's bounds: the mark stays.
        store.prompt(P, "s", 300).await;
        assert_eq!(store.number("SELECT COUNT(*) FROM lifecycle_segments"), 1);
        assert_eq!(store.pending().await, [0_i64; 0]);
        assert_eq!(store.run().await.units.len(), 0);
        assert_eq!(store.number("SELECT COUNT(*) FROM nightly_units"), 1);
    }

    #[tokio::test]
    async fn a_full_unit_puts_its_home_on_the_next_run() {
        let store = Store::new().await;
        // One more than a unit reads.
        for i in 0..=256 {
            store.add(P, &format!("memory {i}")).await;
        }
        store.prompt(P, "s", 0).await;
        let segment = store.end_sessions().await;

        let first = store.run().await.units.remove(0).record;
        assert_eq!((first.read.len(), first.more), (256, true));
        assert_eq!(first.segments, segment);
        let second = store.run().await.units.remove(0).record;
        assert_eq!((second.read.len(), second.more), (1, false));
        assert_eq!(second.segments, [0_i64; 0]);
        assert_eq!(store.run().await.units.len(), 0);
    }

    #[tokio::test]
    async fn a_dry_run_changes_no_byte() {
        let store = Store::new().await;
        let first = store.add(P, "the port is 8080").await;
        let again = store.add(P, "the port is 8080").await;
        store.prompt(P, "s", 0).await;
        store.worked(Q).await;
        let (p, q) = (store.scope(P), store.scope(Q));
        // Q's unit fails: a dry run keeps no failure either.
        let mut panicking = store.job.clone();
        panicking.panics = Some(q);

        let before = store.bytes();
        let dry = ran(&panicking, true).await;
        assert!(store.bytes() == before, "a dry run wrote");
        assert!(dry.units.iter().all(|u| u.id.is_none()), "{dry:?}");
        assert_eq!(outcomes(&dry), [(p, None), (q, Some("panic"))]);
        let supersede = CycleDelta::Supersede {
            old_id: again,
            new_id: first,
        };
        assert_eq!(unit(&dry, p).record.held[0].delta, supersede);

        store.sql(
            "CREATE TABLE last_runs (ended INTEGER);
             CREATE TRIGGER first_run AFTER INSERT ON config WHEN NEW.key = 'nightly_last_run'
             BEGIN INSERT INTO last_runs VALUES (json_extract(NEW.value, '$.ended_at') IS NOT NULL); END;
             CREATE TRIGGER later_run AFTER UPDATE ON config WHEN NEW.key = 'nightly_last_run'
             BEGIN INSERT INTO last_runs VALUES (json_extract(NEW.value, '$.ended_at') IS NOT NULL); END;",
        );
        let real = store.run().await;
        let (dry_p, real_p) = (&unit(&dry, p).record, &unit(&real, p).record);
        assert_eq!(real_p.held, dry_p.held);
        // A dry run names the segments a run would finish, and those without a summary.
        assert_eq!(dry_p.segments.len(), 1, "{dry_p:?}");
        assert_eq!(
            (&real_p.segments, &real_p.no_summary),
            (&dry_p.segments, &dry_p.no_summary)
        );
        assert_eq!(dry_p.no_summary, [(dry_p.segments[0], NoSummary::WentOn)]);
        assert_eq!(read_last_nightly(&store.db).unwrap(), Some(real.clone()));
        // The last-run value is kept at the start and at the end.
        let ends: String = store
            .connection()
            .query_row("SELECT group_concat(ended) FROM last_runs", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(ends, "0,1");
    }

    #[tokio::test]
    async fn a_waiting_segment_is_counted_and_left_unmarked() {
        let store = Store::new().await;
        let done = store.worked(P).await;
        store.prompt(P, "held", 0).await;
        let event = store.number("SELECT MAX(id) FROM events WHERE session_id = 'held'");
        let request = AddFactRequest {
            content: "not embedded yet".into(),
            fact_type: FactType::Semantic,
            source_event_id: Some(event),
            scope: Some(P.into()),
            opts: None,
        };
        store.engine().add_fact_deferred(&request).await.unwrap();
        let held = *store.end_sessions().await.last().unwrap();

        let report = store.run().await;
        assert_eq!(report.run.waiting, 1);
        assert_eq!(report.units.len(), 1);
        assert_eq!(report.units[0].record.segments, [done]);
        assert_eq!(store.pending().await, [held]);
    }

    #[test]
    fn next_run_is_the_next_utc_occurrence() {
        let time = |day, hour, minute, second| {
            Timestamp::from_ymd_hms(2026, 12, day, hour, minute, second).unwrap()
        };
        let at = DailyTime::parse("02:30").unwrap();
        let just_before = time(26, 2, 29, 59) + memory_engine::types::Duration::milliseconds(999);
        for (now, next) in [
            (time(26, 0, 0, 0), time(26, 2, 30, 0)),
            (just_before, time(26, 2, 30, 0)),
            (time(26, 2, 30, 0), time(27, 2, 30, 0)),
            (time(26, 2, 30, 1), time(27, 2, 30, 0)),
            (time(26, 23, 59, 59), time(27, 2, 30, 0)),
        ] {
            assert_eq!(next_run(now, at), next, "{now:?}");
        }
        let midnight = DailyTime::parse("00:00").unwrap();
        assert_eq!(
            next_run(time(31, 23, 59, 59), midnight),
            Timestamp::from_ymd_hms(2027, 1, 1, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn a_time_off_the_grammar_is_refused() {
        for bad in [
            "", "24:00", "02:60", "2:30", "02:3", "02:30Z", "02:30:00", " 02:30", "02:30 ",
            "02-30", "0230", "+2:30", "aa:bb",
        ] {
            assert!(DailyTime::parse(bad).is_err(), "{bad:?}");
        }
        for good in ["00:00", "02:30", "23:59"] {
            assert!(DailyTime::parse(good).is_ok(), "{good:?}");
        }
    }

    #[tokio::test]
    async fn the_operator_listener_is_on_loopback_only() {
        let listener = OperatorListener::bind(0).await.unwrap();
        assert_eq!(listener.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
    }

    #[tokio::test]
    async fn a_stopping_server_ends_a_run_and_a_dry_run() {
        let store = Store::new().await;
        store.worked(P).await;
        let _stop = Arc::clone(&store.server.in_flight).write_owned().await;
        for dry_run in [false, true] {
            let run = store.job.run_once(NightlyTrigger::Request, dry_run).await;
            assert_eq!(run, Err(RunError::Stopping), "dry run: {dry_run}");
        }
        assert_eq!(store.number(WRITTEN), 0);
    }
}
