// SPDX-License-Identifier: AGPL-3.0-or-later
//! Many bots in one process (plan step 6): the bot accounts, the login of every bot at a steady
//! rate, its REP run with the bot's own logic on each tick, the sim metrics before and after
//! the run, and the memory and CPU time of the bot process.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_common::net::bind_udp;
use nw_common::prometheus::Scrape;
use nw_common::sim_metrics::{
    DEAD_REASON, HANDOFF_MOVED, HANDOFF_REFUSED, HANDOFF_TIMEOUT, KIND_LABEL, METRIC_DEATHS,
    METRIC_HANDOFF_SECONDS, METRIC_HANDOFFS, METRIC_REFUSED_MOVES, METRIC_TICK_SECONDS, MOB_KIND,
    ONE_TICK_SECONDS, REASON_LABEL, RESULT_LABEL,
};
use nw_reflect::LoginToken;
use nw_rep_client::login::{WalkSettings, login_token, walk};
use nw_rep_client::rep::{RepClient, RepError};
use nw_rep_client::udp::{ANY_LOCAL, Hold, RepOutcome, RunError, TickFailure, run_rep_on};
use reqwest::Client;
use tokio::sync::watch;
use tokio::task::JoinSet;

/// Check: 99 % of the ticks took at most one tick.
pub const TICKS_FAST: &str = "tick p99 within one tick";
/// Check: no sim refused a move.
pub const NO_REFUSED_MOVES: &str = "no move was refused";
/// Check: the metrics of every sim were read before and after the run.
pub const METRICS_READ: &str = "the metrics of every sim were read";
/// The share of the p99 checks.
pub const P99_SHARE: f64 = 0.99;
/// Letters of a character name suffix: `aaa` to `zzz`.
pub const NAME_SUFFIX_LETTERS: u32 = 3;
const ALPHABET: u32 = 26;
/// Most bots: one name suffix each.
pub const MAX_BOTS: usize = 26 * 26 * 26;
/// Digits of the account number.
const ACCOUNT_DIGITS: usize = 5;
/// Metrics count of a histogram.
const COUNT_SUFFIX: &str = "_count";
/// The row name of the UDP counters in `/proc/net/snmp`.
const SNMP_UDP_ROW: &str = "Udp:";
/// The counter of datagrams dropped for a full receive buffer.
const SNMP_RECEIVE_ERRORS: &str = "RcvbufErrors";
/// The resident memory line of `/proc/self/status`.
const STATUS_RESIDENT: &str = "VmRSS:";
/// Bytes in a kibibyte (`/proc/self/status` counts memory in kB of 1024 bytes).
const BYTES_PER_KIB: u64 = 1024;
/// The clock ticks of a second in `/proc/<pid>/stat` (`USER_HZ`, 100 on Linux).
const USER_HZ: f64 = 100.0;
/// The 1-based fields of `/proc/<pid>/stat` after the command name that hold the user and the
/// system CPU time (fields 14 and 15 of the whole line; the name is field 2).
const STAT_USER_TIME_AFTER_NAME: usize = 11;
/// See [`STAT_USER_TIME_AFTER_NAME`].
const STAT_SYSTEM_TIME_AFTER_NAME: usize = 12;

/// One named check and its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Check {
    /// What it checks.
    pub name: &'static str,
    /// Whether it passed.
    pub passed: bool,
}

/// The bots of a run and how they log in.
#[derive(Debug, Clone, PartialEq)]
pub struct FleetSettings {
    /// Bots to run.
    pub bots: usize,
    /// Account names are this and a number.
    pub account_prefix: String,
    /// Character names are this and three letters.
    pub character_prefix: String,
    /// The creation settings of a new bot character.
    pub creation_params: String,
    /// The password of every bot account.
    pub password: String,
    /// `https://login.<domain>`.
    pub login_url: String,
    /// `https://game.<domain>`.
    pub game_url: String,
    /// New bots per second.
    pub bots_per_second: u32,
    /// Time in the world per bot; `None` until the run is told to stop.
    pub duration: Option<Duration>,
    /// Longest wait for a registration response.
    pub registration_timeout: Duration,
    /// The metrics URL of every sim.
    pub metrics_urls: Vec<String>,
    /// Receive and send buffer of each bot socket, in bytes.
    pub udp_buffer_bytes: usize,
    /// Whether a bot that the server closed, or whose run failed, logs in again while its time
    /// in the world lasts ([`RECONNECT_PAUSE`]).
    pub reconnect: bool,
}

/// The pause from a closed connection, or a failed login, to the next login of a bot that
/// reconnects (Inferred: the owner saw the client come back into the game by itself after a
/// server stop, 2026-12-11; the client's own retry pause is Unknown).
pub const RECONNECT_PAUSE: Duration = Duration::from_secs(10);

/// The logic of one bot of a run.
pub trait FleetBot: Send + 'static {
    /// What the bot reports at the end.
    type Report: Send + 'static;
    /// What fails in a tick.
    type Error: Into<TickFailure>;

    /// The login answer admitted the bot as the character `character` (UUID text, when the
    /// answer names one). A bot that needs no character id ignores it.
    fn admitted(&mut self, _character: Option<&str>) {}

    /// One tick of the REP run, `since` the registration.
    ///
    /// # Errors
    ///
    /// Returns [`Self::Error`] when a message cannot be sent; the run stops.
    fn tick(
        &mut self,
        client: &mut RepClient,
        outcome: &mut RepOutcome,
        since: Duration,
    ) -> Result<(), Self::Error>;

    /// The connection ended (`why`) and the bot logs in again: it starts from a new world, as
    /// a client that came back. A bot that keeps nothing ignores it.
    fn reconnecting(&mut self, _why: &str) {}

    /// The report of a run that ended.
    fn report(self, outcome: &RepOutcome) -> Self::Report;

    /// The report of a bot that could not run.
    fn failed(error: String) -> Self::Report;
}

/// Makes the REP client of a bot.
pub type NewClient = Arc<dyn Fn(LoginToken) -> Result<RepClient, RepError> + Send + Sync>;

/// Makes bot `n`.
pub type NewBot<B> = Arc<dyn Fn(usize) -> B + Send + Sync>;

/// The sums of the sim metrics over the run.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SimTotals {
    /// Handoffs that moved a player.
    pub moved: f64,
    /// Handoffs refused or not answered in time.
    pub failed: f64,
    /// Handoffs within one tick.
    pub handoffs_within_tick: f64,
    /// Every handoff.
    pub handoffs: f64,
    /// Ticks within one tick.
    pub ticks_within_tick: f64,
    /// Every tick.
    pub ticks: f64,
    /// Moves of living players that a sim refused.
    pub refused_moves: f64,
    /// Moves that arrived after the player's death: the client learns of a death only when its
    /// 4299 arrives, so these are not faults.
    pub dead_moves: f64,
    /// Mobs that died.
    pub mob_deaths: f64,
}

impl SimTotals {
    /// The totals of a scrape of every sim.
    pub fn of(scrape: &Scrape) -> Self {
        let result = |value| Some((RESULT_LABEL, value));
        let count = |histogram: &str| scrape.total(&format!("{histogram}{COUNT_SUFFIX}"), None);
        let dead_moves = scrape.total(METRIC_REFUSED_MOVES, Some((REASON_LABEL, DEAD_REASON)));
        Self {
            moved: scrape.total(METRIC_HANDOFFS, result(HANDOFF_MOVED)),
            failed: scrape.total(METRIC_HANDOFFS, result(HANDOFF_REFUSED))
                + scrape.total(METRIC_HANDOFFS, result(HANDOFF_TIMEOUT)),
            handoffs_within_tick: scrape.bucket(METRIC_HANDOFF_SECONDS, ONE_TICK_SECONDS),
            handoffs: count(METRIC_HANDOFF_SECONDS),
            ticks_within_tick: scrape.bucket(METRIC_TICK_SECONDS, ONE_TICK_SECONDS),
            ticks: count(METRIC_TICK_SECONDS),
            refused_moves: scrape.total(METRIC_REFUSED_MOVES, None) - dead_moves,
            dead_moves,
            mob_deaths: scrape.total(METRIC_DEATHS, Some((KIND_LABEL, MOB_KIND))),
        }
    }

    /// What happened between `before` and `self`.
    pub fn since(&self, before: &Self) -> Self {
        Self {
            moved: self.moved - before.moved,
            failed: self.failed - before.failed,
            handoffs_within_tick: self.handoffs_within_tick - before.handoffs_within_tick,
            handoffs: self.handoffs - before.handoffs,
            ticks_within_tick: self.ticks_within_tick - before.ticks_within_tick,
            ticks: self.ticks - before.ticks,
            refused_moves: self.refused_moves - before.refused_moves,
            dead_moves: self.dead_moves - before.dead_moves,
            mob_deaths: self.mob_deaths - before.mob_deaths,
        }
    }

    /// The checks of the sim metrics: ticks, refused moves of living players, and every page
    /// read.
    pub fn checks(&self, unread_metrics: usize, metrics_urls: &[String]) -> [Check; 3] {
        [
            Check {
                name: TICKS_FAST,
                passed: p99(self.ticks_within_tick, self.ticks),
            },
            Check {
                name: NO_REFUSED_MOVES,
                passed: self.refused_moves == 0.0,
            },
            Check {
                name: METRICS_READ,
                passed: !metrics_urls.is_empty() && unread_metrics == 0,
            },
        ]
    }
}

/// Whether `within` is at least [`P99_SHARE`] of `total`, and `total` is above 0.
pub fn p99(within: f64, total: f64) -> bool {
    total > 0.0 && within / total >= P99_SHARE
}

/// `part / whole`, or 0 for no whole.
pub fn ratio(part: f64, whole: f64) -> f64 {
    if whole > 0.0 { part / whole } else { 0.0 }
}

/// Every bot report and the sim totals of a run.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FleetRun<R> {
    /// One report per bot.
    pub bots: Vec<R>,
    /// The sim metrics of the run.
    pub sims: SimTotals,
    /// Metrics pages that could not be read, before and after the run.
    pub unread_metrics: usize,
}

/// How many bots stopped with each error, by error text.
pub fn error_kinds<'a>(errors: impl Iterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut kinds = BTreeMap::new();
    for error in errors {
        *kinds.entry(error).or_default() += 1;
    }
    kinds
}

/// The account and character names of bot `n`: the account prefix and five digits, the
/// character prefix and three letters (character names hold letters only).
pub fn bot_names(account_prefix: &str, character_prefix: &str, n: usize) -> (String, String) {
    let account = format!("{account_prefix}{n:0ACCOUNT_DIGITS$}");
    let mut suffix = String::new();
    let mut rest = u32::try_from(n).unwrap_or(u32::MAX);
    for _ in 0..NAME_SUFFIX_LETTERS {
        suffix.insert(0, char::from(b'a' + (rest % ALPHABET) as u8));
        rest /= ALPHABET;
    }
    (account, format!("{character_prefix}{suffix}"))
}

/// The datagrams the PC dropped for a full UDP receive buffer, from the text of
/// `/proc/net/snmp`.
pub fn udp_receive_errors(snmp: &str) -> Option<u64> {
    let mut rows = snmp.lines().filter(|line| line.starts_with(SNMP_UDP_ROW));
    let names = rows.next()?;
    let values = rows.next()?;
    let column = names
        .split_whitespace()
        .position(|name| name == SNMP_RECEIVE_ERRORS)?;
    values.split_whitespace().nth(column)?.parse().ok()
}

/// The memory and CPU time of the bot process (the step 6 report).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ProcessUse {
    /// Resident memory, bytes.
    pub resident_bytes: u64,
    /// User and system CPU time, s.
    pub cpu_seconds: f64,
}

impl ProcessUse {
    /// The use read from the text of `/proc/self/status` and `/proc/self/stat`.
    pub fn parse(status: &str, stat: &str) -> Option<Self> {
        let resident_kib: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix(STATUS_RESIDENT))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        // The command name is in brackets and may hold spaces: the fields count after it.
        let after_name = &stat[stat.rfind(')')? + 1..];
        let mut fields = after_name.split_whitespace();
        let user: f64 = fields
            .clone()
            .nth(STAT_USER_TIME_AFTER_NAME)?
            .parse()
            .ok()?;
        let system: f64 = fields.nth(STAT_SYSTEM_TIME_AFTER_NAME)?.parse().ok()?;
        Some(Self {
            resident_bytes: resident_kib * BYTES_PER_KIB,
            cpu_seconds: (user + system) / USER_HZ,
        })
    }

    /// The use of this process now; `None` off Linux.
    pub fn now() -> Option<Self> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        Self::parse(&status, &stat)
    }
}

/// The part of the line that says every bot of a run is started; the admin panel reads it to
/// start the next batch.
pub const BOTS_STARTED_MARK: &str = " bots started in ";

/// The line that says `bots` bots started in `took`.
pub fn started_line(bots: usize, took: Duration) -> String {
    format!("{bots}{BOTS_STARTED_MARK}{:.1} s", took.as_secs_f64())
}

/// Runs every bot, `bots_per_second` new ones each second, and reads the sim metrics before and
/// after. A stop ends the starts: bots not yet started do not start.
pub async fn run_fleet<B: FleetBot>(
    http: &Client,
    fleet: Arc<FleetSettings>,
    new_client: NewClient,
    new_bot: NewBot<B>,
    stop: watch::Receiver<bool>,
    mut report: impl FnMut(String),
) -> FleetRun<B::Report> {
    let before = scrape(http, &fleet.metrics_urls, &mut report).await;
    let mut bots = JoinSet::new();
    let pause = Duration::from_secs(1) / fleet.bots_per_second.max(1);
    let started = Instant::now();
    let mut stopped = stop.clone();
    for n in 0..fleet.bots {
        if *stopped.borrow() {
            break;
        }
        let (http, fleet, new_client) = (http.clone(), Arc::clone(&fleet), Arc::clone(&new_client));
        let bot = new_bot(n);
        let hold = fleet
            .duration
            .map_or_else(|| Hold::UntilStopped(stop.clone()), Hold::For);
        bots.spawn(async move { run_bot(&http, &fleet, n, &*new_client, bot, hold).await });
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            // An error means the sender is gone: nobody can stop the run, so only the pause ends.
            Ok(()) = stopped.changed() => {}
        }
    }
    report(started_line(bots.len(), started.elapsed()));
    let mut reports = Vec::with_capacity(fleet.bots);
    while let Some(done) = bots.join_next().await {
        reports.push(done.unwrap_or_else(|error| B::failed(error.to_string())));
    }
    let after = scrape(http, &fleet.metrics_urls, &mut report).await;
    FleetRun {
        bots: reports,
        sims: after.totals.since(&before.totals),
        unread_metrics: before.unread + after.unread,
    }
}

async fn run_bot<B: FleetBot>(
    http: &Client,
    fleet: &FleetSettings,
    n: usize,
    new_client: &(dyn Fn(LoginToken) -> Result<RepClient, RepError> + Send + Sync),
    mut bot: B,
    hold: Hold,
) -> B::Report {
    let ends = match &hold {
        Hold::For(time) => Some(Instant::now() + *time),
        Hold::UntilStopped(_) => None,
    };
    let mut got_in = false;
    loop {
        let this_hold = match &hold {
            Hold::UntilStopped(stop) => Hold::UntilStopped(stop.clone()),
            Hold::For(_) => Hold::For(ends.map_or(Duration::ZERO, |ends| {
                ends.saturating_duration_since(Instant::now())
            })),
        };
        let ran =
            connect_and_run(http, fleet, n, new_client, &mut bot, this_hold, &mut got_in).await;
        let why = match after_run(ran, fleet.reconnect, !got_in) {
            AfterRun::Report(outcome) => return bot.report(&outcome),
            AfterRun::Fail(error) => return B::failed(error),
            AfterRun::Again(why) => why,
        };
        let over = match &hold {
            Hold::UntilStopped(stop) => *stop.borrow(),
            Hold::For(_) => ends.is_some_and(|ends| Instant::now() + RECONNECT_PAUSE >= ends),
        };
        if over {
            return B::failed(why);
        }
        tokio::time::sleep(RECONNECT_PAUSE).await;
        bot.reconnecting(&why);
    }
}

/// The reason a bot logs in again after a connection the server closed.
pub const CLOSED_BY_SERVER: &str = "closed by the server";

/// What a bot does after one connection.
#[derive(Debug)]
enum AfterRun {
    /// It reports this run: the run ended as it was held, or the bot does not reconnect.
    Report(RepOutcome),
    /// It stops with this error.
    Fail(String),
    /// It logs in again; the reason.
    Again(String),
}

/// What a bot does after the connection `ran`: one that the server closed, or that failed
/// after a connection got into the game, logs in again when the fleet `reconnect`s. A failure
/// while no connection got in yet (`never_in`) stops the bot: a fault of the run's set-up, not a
/// server stop (live 2026-12-14: a stack stop after 10 min in the game silenced the first
/// connection, and the bots stopped).
fn after_run(ran: Result<RepOutcome, String>, reconnect: bool, never_in: bool) -> AfterRun {
    match ran {
        Ok(outcome) if !outcome.closed_by_server || !reconnect => AfterRun::Report(outcome),
        Ok(_) => AfterRun::Again(CLOSED_BY_SERVER.to_owned()),
        Err(error) if !reconnect || never_in => AfterRun::Fail(error),
        Err(error) => AfterRun::Again(error),
    }
}

/// One login and REP run of bot `n`, held for `hold`; `got_in` turns true at its first tick,
/// after the registration.
async fn connect_and_run<B: FleetBot>(
    http: &Client,
    fleet: &FleetSettings,
    n: usize,
    new_client: &(dyn Fn(LoginToken) -> Result<RepClient, RepError> + Send + Sync),
    bot: &mut B,
    hold: Hold,
    got_in: &mut bool,
) -> Result<RepOutcome, String> {
    let (account, character_name) = bot_names(&fleet.account_prefix, &fleet.character_prefix, n);
    let walk_settings = WalkSettings {
        login_url: fleet.login_url.clone(),
        game_url: fleet.game_url.clone(),
        account,
        password: fleet.password.clone(),
        character_name,
        creation_params: fleet.creation_params.clone(),
    };
    let admission = walk(http, &walk_settings, |_| {})
        .await
        .map_err(|error| error.to_string())?;
    bot.admitted(admission.token.character_id.as_deref());
    let client = new_client(login_token(&admission.token)).map_err(|error| error.to_string())?;
    let socket = socket(fleet.udp_buffer_bytes).map_err(|error| error.to_string())?;
    run_rep_on(
        socket,
        admission.rep_address,
        client,
        hold,
        fleet.registration_timeout,
        |client, outcome, since| {
            *got_in = true;
            bot.tick(client, outcome, since)
        },
    )
    .await
    .map_err(|error| error.to_string())
}

/// A bot socket with `buffer_bytes` buffers.
fn socket(buffer_bytes: usize) -> Result<tokio::net::UdpSocket, RunError> {
    let any = ANY_LOCAL.parse().map_err(std::io::Error::other)?;
    Ok(bind_udp(any, buffer_bytes, false)?)
}

/// The metrics of every sim at one time.
struct Scraped {
    totals: SimTotals,
    unread: usize,
}

/// The totals of every sim's metrics; a page that cannot be read is reported and counted.
async fn scrape(http: &Client, urls: &[String], report: &mut impl FnMut(String)) -> Scraped {
    let mut sum = Scrape::default();
    let mut unread = 0;
    for url in urls {
        let text = match http
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
        {
            Ok(response) => response.text().await,
            Err(error) => Err(error),
        };
        match text {
            Ok(text) => sum.add(&Scrape::parse(&text)),
            Err(error) => {
                unread += 1;
                report(format!("metrics of {url} not read: {error}"));
            }
        }
    }
    Scraped {
        totals: SimTotals::of(&sum),
        unread,
    }
}

/// Fleet settings for tests.
#[cfg(any(test, feature = "test-util"))]
pub mod test_support {
    use super::*;

    /// Two bots for `duration`, with one metrics URL; the login fails (no login URL).
    pub fn test_fleet(duration: Duration) -> FleetSettings {
        FleetSettings {
            bots: 2,
            account_prefix: "bot".to_owned(),
            character_prefix: "Swarm".to_owned(),
            creation_params: nw_rep_client::login::CHARACTER_CREATION_PARAMS.to_owned(),
            password: "password-ok".to_owned(),
            login_url: String::new(),
            game_url: String::new(),
            bots_per_second: 50,
            duration: Some(duration),
            registration_timeout: duration,
            metrics_urls: vec!["http://127.0.0.1:9102/metrics".to_owned()],
            udp_buffer_bytes: 1 << 20,
            reconnect: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::convert::Infallible;

    use super::test_support::test_fleet;
    use super::*;

    #[test]
    fn a_reconnecting_bot_logs_in_again_after_a_close_or_a_failure_once_in() {
        let closed = || RepOutcome {
            closed_by_server: true,
            ..RepOutcome::default()
        };
        let failure = || Err("timed out".to_owned());
        let never_in = true;
        let was_in = false;
        assert!(matches!(
            after_run(Ok(RepOutcome::default()), true, was_in),
            AfterRun::Report(_)
        ));
        assert!(matches!(
            after_run(Ok(closed()), false, was_in),
            AfterRun::Report(_)
        ));
        assert!(matches!(
            after_run(Ok(closed()), true, never_in),
            AfterRun::Again(why) if why == CLOSED_BY_SERVER
        ));
        assert!(matches!(
            after_run(failure(), true, never_in),
            AfterRun::Fail(_)
        ));
        assert!(matches!(
            after_run(failure(), false, was_in),
            AfterRun::Fail(_)
        ));
        assert!(matches!(
            after_run(failure(), true, was_in),
            AfterRun::Again(_)
        ));
    }

    struct Idle;

    impl FleetBot for Idle {
        type Report = String;
        type Error = Infallible;

        fn tick(
            &mut self,
            _: &mut RepClient,
            _: &mut RepOutcome,
            _: Duration,
        ) -> Result<(), Infallible> {
            Ok(())
        }

        fn report(self, _: &RepOutcome) -> String {
            String::new()
        }

        fn failed(error: String) -> String {
            error
        }
    }

    /// No bot of these tests gets past its login (the settings hold no login URL).
    fn no_client() -> NewClient {
        Arc::new(|_| unreachable!("the login fails first"))
    }

    #[test]
    fn the_started_line_holds_the_mark_the_panel_reads() {
        assert!(started_line(10, Duration::from_millis(200)).contains(BOTS_STARTED_MARK));
    }

    #[tokio::test]
    async fn a_fleet_nobody_can_stop_keeps_its_pace() {
        const BOTS: usize = 3;
        const PER_SECOND: u32 = 10;
        /// Two pauses of 100 ms between three starts.
        const SHORTEST: Duration = Duration::from_millis(200);
        nw_common::tls::install_crypto_provider();
        let mut fleet = test_fleet(SHORTEST);
        fleet.bots = BOTS;
        fleet.bots_per_second = PER_SECOND;
        fleet.metrics_urls = Vec::new();
        let (stop, stopped) = watch::channel(false);
        drop(stop);
        let started = Instant::now();
        let run = run_fleet(
            &Client::new(),
            Arc::new(fleet),
            no_client(),
            Arc::new(|_| Idle),
            stopped,
            |_| {},
        )
        .await;
        assert_eq!(run.bots.len(), BOTS);
        assert!(started.elapsed() >= SHORTEST, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_stopped_fleet_starts_no_more_bots() {
        /// Far more bots than the wait below lets start at one per second.
        const BOTS: usize = 1000;
        const WAIT: Duration = Duration::from_secs(5);
        nw_common::tls::install_crypto_provider();
        let mut fleet = test_fleet(WAIT);
        fleet.bots = BOTS;
        fleet.bots_per_second = 1;
        fleet.duration = None;
        fleet.metrics_urls = Vec::new();
        let (_stop, stopped) = watch::channel(true);
        let run = tokio::time::timeout(
            WAIT,
            run_fleet(
                &Client::new(),
                Arc::new(fleet),
                no_client(),
                Arc::new(|_| Idle),
                stopped,
                |_| {},
            ),
        )
        .await
        .expect("a stopped fleet ends");
        assert!(run.bots.is_empty(), "{} bots started", run.bots.len());
    }

    #[test]
    fn bot_names_are_letters_and_unique() {
        let names: Vec<(String, String)> = (0..MAX_BOTS)
            .map(|n| bot_names("bot", "Swarm", n))
            .collect();
        assert_eq!(names[0], ("bot00000".to_owned(), "Swarmaaa".to_owned()));
        assert_eq!(names[27].1, "Swarmabb");
        let characters: BTreeSet<&String> = names.iter().map(|(_, character)| character).collect();
        let accounts: BTreeSet<&String> = names.iter().map(|(account, _)| account).collect();
        assert_eq!((characters.len(), accounts.len()), (MAX_BOTS, MAX_BOTS));
        assert!(
            characters
                .iter()
                .all(|name| name.bytes().all(|byte| byte.is_ascii_alphabetic()))
        );
    }

    #[test]
    fn bot_errors_are_counted_by_kind() {
        const REFUSED: &str = "no registration response";
        const QUEUE: &str = "login queue timed out";
        let kinds: Vec<(&str, usize)> = error_kinds([REFUSED, QUEUE, REFUSED].into_iter())
            .into_iter()
            .collect();
        assert_eq!(kinds, vec![(QUEUE, 1), (REFUSED, 2)]);
        assert!(error_kinds(std::iter::empty()).is_empty());
    }

    #[test]
    fn the_udp_receive_errors_are_read() {
        let snmp = "Ip: Forwarding DefaultTTL\nIp: 1 64\n\
                    Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors\n\
                    Udp: 147 1 50 123 49 0\n";
        assert_eq!(udp_receive_errors(snmp), Some(49));
        assert_eq!(udp_receive_errors("nothing"), None);
    }

    #[test]
    fn the_process_use_is_read() {
        const STATUS: &str = "Name:\tclient-bot\nVmPeak:\t  900 kB\nVmRSS:\t  2048 kB\n";
        // pid (name with spaces) state ppid pgrp session tty tpgid flags minflt cminflt majflt
        // cmajflt utime stime ...
        const STAT: &str = "42 (client bot) S 1 42 42 0 -1 4194560 10 0 0 0 250 50 0 0 20 0";
        let used = ProcessUse::parse(STATUS, STAT).expect("the use reads");
        assert_eq!(used.resident_bytes, 2048 * BYTES_PER_KIB);
        assert!((used.cpu_seconds - 3.0).abs() < f64::EPSILON);
        assert_eq!(ProcessUse::parse("", STAT), None);
        // Reading the live process use reads /proc, which only Unix has.
        if cfg!(unix) {
            assert!(ProcessUse::now().is_some(), "the test runs on Linux");
        }
    }

    #[test]
    fn sim_totals_come_from_the_metrics_and_their_change() {
        let text = format!(
            "{METRIC_HANDOFFS}{{{RESULT_LABEL}=\"{HANDOFF_MOVED}\"}} 10\n\
             {METRIC_HANDOFFS}{{{RESULT_LABEL}=\"{HANDOFF_TIMEOUT}\"}} 1\n\
             {METRIC_HANDOFF_SECONDS}_bucket{{le=\"0.033\"}} 9\n\
             {METRIC_HANDOFF_SECONDS}_count 11\n\
             {METRIC_REFUSED_MOVES}{{reason=\"too_fast\"}} 2\n\
             {METRIC_REFUSED_MOVES}{{reason=\"dead\"}} 4\n\
             {METRIC_DEATHS}{{{KIND_LABEL}=\"{MOB_KIND}\"}} 5\n\
             {METRIC_DEATHS}{{{KIND_LABEL}=\"player\"}} 3\n"
        );
        let totals = SimTotals::of(&Scrape::parse(&text));
        assert_eq!((totals.moved, totals.failed), (10.0, 1.0));
        assert_eq!(
            (totals.refused_moves, totals.dead_moves),
            (2.0, 4.0),
            "a move that arrives after the death is not a refused live move"
        );
        assert_eq!((totals.handoffs_within_tick, totals.handoffs), (9.0, 11.0));
        assert_eq!(totals.mob_deaths, 5.0, "mob deaths only");
        assert_eq!(totals.since(&totals), SimTotals::default());
    }
}
