//! Resource limits (`[limits]` in `jumelle.toml`, ADR 0023): CPU time and content bytes
//! paced in the worker loops, and a lower scheduling priority for the worker threads.
//!
//! Pacing is a token bucket per resource with a burst of one second: a worker charges
//! what it used (thread CPU time, bytes read or written) and, when the bucket is in debt,
//! sleeps until it is repaid. Each [`Pacer`] belongs to one session (the daemon hosts
//! several, with their own limits), and only its own threads are charged and lowered.
//!
//! Where a worker may sleep is decided by its *phase*. A *calm* worker (scanning, hashing,
//! the pause before a round's intent, copies that create a file) may sleep and run at low
//! priority. An *urgent* one (the Windows and WSL steps, copies that replace a file moved
//! aside, the journal) charges what it uses but never sleeps and keeps its priority, so
//! that no crash window gets longer: the bytes of the urgent copies are paid before the
//! round's intent ([`Pacer::prepay`]), and the CPU they use is paid by the next calm
//! work, at most [`PREPAY_MAX`] of it (past that, urgent work exceeds the average). A
//! stop lifts the pacing at once (sleeps end within [`SLICE`]); the priority
//! stays.
//!
//! On the WSL side the peer paces only its scan, with at most [`PEER_BUDGET`] of sleep per
//! round: it cannot be told about a stop without a protocol change, so the controller
//! adds that budget to the time it gives a stopping round, and its copies are paced by the
//! controller on its behalf ([`Pacer::transfer`]).
//!
//! A sleeping worker must not keep the user's folders locked: on Windows a folder cannot
//! be renamed while a handle below it is open, and a round caches directory handles
//! ([`crate::tree::Tree`]). A worker given a *release* drops that cache before it
//! sleeps, when the last drop is [`RELEASE_AFTER`] old or the sleep is that long; every later use re-resolves its
//! folder with the no-follow walk and the spelling check, as at the start of a round.

mod os;
#[cfg(test)]
mod session_tests;

use crate::{StopToken, trace::trace};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// What a session may use on each side, every field optional.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limits {
    /// Share of all the logical processors of a side, `0.01 <= cpu <= 1` (`cpu = "25%"`).
    pub cpu: Option<f64>,
    /// Bytes per second of file content each side reads or writes (copies, and reads for
    /// hashing), at least [`MIN_RATE`].
    pub max_rate: Option<u64>,
    /// Scheduling priority of the worker threads.
    pub priority: Priority,
}

/// Scheduling priority of a session's worker threads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Priority {
    /// As any program.
    #[default]
    Normal,
    /// Other programs go first: background mode on Windows, nice 10 and the idle I/O
    /// class on Linux.
    Low,
}

/// The lowest `max-rate`: a data frame (256 KiB) then takes at most a quarter second.
pub const MIN_RATE: u64 = 1 << 20;

/// The longest the peer sleeps for its limits in one round (see the module comment).
pub const PEER_BUDGET: Duration = Duration::from_secs(30);

/// The longest [`Pacer::prepay`] sleeps in one round. The urgent copies' sizes come from
/// the scans, the WSL ones from an untrusted peer: what a claimed size makes this side
/// sleep without the bytes ever arriving is bounded by this; bytes past it are charged
/// as they arrive. It also bounds the debt urgent work leaves for calm work to pay: past
/// it, urgent work exceeds the average (it cannot wait, and paying hours later would
/// stall every later round).
pub const PREPAY_MAX: Duration = Duration::from_secs(30);

/// The longest one sleep lasts before the stop is looked at again.
const SLICE: Duration = Duration::from_millis(50);

/// The burst a bucket allows: about one second of its rate.
const BURST: Duration = Duration::from_secs(1);

/// Sleep after which the cached folder handles are dropped (see the module comment).
pub(crate) const RELEASE_AFTER: Duration = Duration::from_secs(1);

/// The environment variable that carries the peer's limits (ADR 0023). The controller
/// sets it on the `wsl.exe` it starts (and lists it in `WSLENV`); nothing else does.
pub(crate) const PEER_ENV: &str = "JUMELLE_PEER_LIMITS";

/// The line a peer that applies its limits prints on its standard error first.
pub(crate) const PEER_ACK: &str = "jumelle-peer: limits applied";

impl Limits {
    /// True when nothing is limited: no pacer, no change of behaviour.
    pub fn is_unlimited(&self) -> bool {
        self.cpu.is_none() && self.max_rate.is_none() && self.priority == Priority::Normal
    }

    /// True when a worker may have to sleep.
    pub(crate) fn paces(&self) -> bool {
        self.cpu.is_some() || self.max_rate.is_some()
    }

    /// Checks the ranges; the error names the key.
    pub fn validate(&self) -> Result<(), String> {
        // At least 1%: a smaller share (which only another peer could send) would make
        // a sleep longer than any round.
        if let Some(cpu) = self.cpu
            && !(0.01..=1.0).contains(&cpu)
        {
            return Err(format!(
                "limits.cpu must be between 1% and 100%, not {}%",
                cpu * 100.0
            ));
        }
        if let Some(rate) = self.max_rate
            && rate < MIN_RATE
        {
            return Err(format!(
                "limits.max-rate must be at least 1MiB/s, not {rate} bytes/s"
            ));
        }
        Ok(())
    }

    /// The value of [`PEER_ENV`]: `v1;cpu=0.25;rate=52428800;priority=low;budget-ms=30000`.
    pub(crate) fn to_env(&self, budget: Duration) -> String {
        let mut text = String::from("v1");
        if let Some(cpu) = self.cpu {
            text.push_str(&format!(";cpu={cpu}"));
        }
        if let Some(rate) = self.max_rate {
            text.push_str(&format!(";rate={rate}"));
        }
        if self.priority == Priority::Low {
            text.push_str(";priority=low");
        }
        text.push_str(&format!(";budget-ms={}", budget.as_millis()));
        text
    }

    /// Reads [`to_env`](Self::to_env)'s form, strictly: any unknown key or bad value is an
    /// error (the peer then runs without limits and says so).
    pub fn from_env(text: &str) -> Result<(Self, Duration), String> {
        let mut parts = text.split(';');
        if parts.next() != Some("v1") {
            return Err(format!(
                "unknown format {:?}",
                text.get(..16).unwrap_or(text)
            ));
        }
        let mut limits = Limits::default();
        let mut budget = PEER_BUDGET;
        for part in parts {
            let (key, value) = part
                .split_once('=')
                .ok_or_else(|| format!("{part:?} is not key=value"))?;
            let bad = || format!("bad value for {key}");
            match key {
                "cpu" => limits.cpu = Some(value.parse().map_err(|_| bad())?),
                "rate" => limits.max_rate = Some(value.parse().map_err(|_| bad())?),
                "priority" if value == "low" => limits.priority = Priority::Low,
                "priority" if value == "normal" => limits.priority = Priority::Normal,
                "budget-ms" => {
                    let ms: u64 = value.parse().map_err(|_| bad())?;
                    budget = Duration::from_millis(ms).min(PEER_BUDGET);
                }
                _ => return Err(format!("unknown key {key:?}")),
            }
        }
        limits.validate()?;
        Ok((limits, budget))
    }

    /// For humans: `cpu 25%, max-rate 50 MiB/s, priority low`.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(cpu) = self.cpu {
            parts.push(format!("cpu {}%", (cpu * 100.0 * 10.0).round() / 10.0));
        }
        if let Some(rate) = self.max_rate {
            parts.push(format!("max-rate {}/s", crate::human_bytes(rate)));
        }
        if self.priority == Priority::Low {
            parts.push("priority low".into());
        }
        if parts.is_empty() {
            "none".into()
        } else {
            parts.join(", ")
        }
    }
}

/// Monotonic time and sleep, injected so that tests run on a virtual clock.
pub(crate) trait Clock: Send + Sync {
    /// Time since an arbitrary origin; never decreases.
    fn now(&self) -> Duration;
    /// Sleeps about `d` (at most [`SLICE`] is asked at a time).
    fn sleep(&self, d: Duration);
}

struct RealClock(Instant);

impl Clock for RealClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// A token bucket: `level` units available, refilled at `rate` per second up to `burst`.
/// Charging may take it below zero (a debt): the charger then waits until it is repaid.
#[derive(Debug)]
pub(crate) struct Bucket {
    rate: f64,
    burst: f64,
    level: f64,
    at: Duration,
}

impl Bucket {
    /// A full bucket (an idle start has its burst available).
    pub(crate) fn new(rate: f64, now: Duration) -> Self {
        let burst = rate * BURST.as_secs_f64();
        Self {
            rate,
            burst,
            level: burst,
            at: now,
        }
    }

    fn refill(&mut self, now: Duration) {
        let elapsed = now.saturating_sub(self.at).as_secs_f64();
        self.level = (self.level + elapsed * self.rate).min(self.burst);
        self.at = self.at.max(now);
    }

    /// Takes `amount` units; returns how long to wait until the debt this leaves (if any)
    /// is repaid.
    pub(crate) fn charge(&mut self, now: Duration, amount: f64) -> Duration {
        self.refill(now);
        self.level -= amount;
        self.debt(now)
    }

    /// How long until the bucket is out of debt.
    pub(crate) fn debt(&mut self, now: Duration) -> Duration {
        self.refill(now);
        if self.level >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.level / self.rate)
        }
    }

    /// Charges urgent work, which never waits: it takes the bucket at most [`PREPAY_MAX`]
    /// of the rate into debt, and forgives the rest of what it used (never a debt it
    /// found).
    fn charge_urgent(&mut self, now: Duration, amount: f64) {
        self.refill(now);
        let floor = self.level.min(-self.rate * PREPAY_MAX.as_secs_f64());
        self.level = (self.level - amount).max(floor);
    }

    /// Forgives any debt (the peer, when its budget could not pay it).
    fn forgive(&mut self, now: Duration) {
        self.refill(now);
        self.level = self.level.max(0.0);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One session's pacing on one side. Shared (an `Arc`) by every clone of the options and
/// every worker thread of the session.
pub(crate) struct Pacer {
    limits: Limits,
    clock: Arc<dyn Clock>,
    /// Seconds of CPU time of this side.
    cpu: Option<Mutex<Bucket>>,
    /// Content bytes of this side.
    own: Option<Mutex<Bucket>>,
    /// The other side's copy bytes, paced here on its behalf (the controller only).
    other: Option<Mutex<Bucket>>,
    /// Sleep allowed per round (the peer); `None`: unbounded.
    budget: Option<Duration>,
    left: Mutex<Option<Duration>>,
    /// The stop that lifts the pacing, if any.
    stop: Mutex<Option<StopToken>>,
    lifted: AtomicBool,
    /// What [`prepay`](Self::prepay) paid for and urgent copies have not used yet, on this
    /// side and the other.
    credit: Mutex<(u64, u64)>,
    /// The old-peer warning was given (once per pacer).
    warned: AtomicBool,
    /// Time spent sleeping, for traces and measurements.
    slept: Mutex<Duration>,
    /// When (on `clock`) the cached folder handles were last released.
    released: Mutex<Duration>,
}

impl std::fmt::Debug for Pacer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pacer")
            .field("limits", &self.limits)
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl Pacer {
    /// The controller's pacer: this side's CPU and bytes, and the peer side's copies.
    pub(crate) fn controller(limits: Limits) -> Self {
        Self::new(
            limits,
            Arc::new(RealClock(Instant::now())),
            processors(),
            true,
            None,
        )
    }

    /// The peer's pacer: its CPU and bytes, at most `budget` of sleep per round.
    pub(crate) fn peer(limits: Limits, budget: Duration) -> Self {
        Self::new(
            limits,
            Arc::new(RealClock(Instant::now())),
            processors(),
            false,
            Some(budget),
        )
    }

    pub(crate) fn new(
        limits: Limits,
        clock: Arc<dyn Clock>,
        processors: usize,
        other: bool,
        budget: Option<Duration>,
    ) -> Self {
        let now = clock.now();
        let cpu = limits
            .cpu
            .map(|share| Mutex::new(Bucket::new(share * processors.max(1) as f64, now)));
        let bytes = |rate: u64| Mutex::new(Bucket::new(rate as f64, now));
        Self {
            own: limits.max_rate.map(bytes),
            other: limits.max_rate.filter(|_| other).map(bytes),
            cpu,
            limits,
            clock,
            budget,
            left: Mutex::new(budget),
            stop: Mutex::new(None),
            lifted: AtomicBool::new(false),
            credit: Mutex::new((0, 0)),
            warned: AtomicBool::new(false),
            slept: Mutex::new(Duration::ZERO),
            released: Mutex::new(Duration::ZERO),
        }
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.limits
    }

    /// A stop of `token` lifts the pacing from now on (a session's stop, `daemon stop`).
    pub(crate) fn attach(&self, token: &StopToken) {
        *lock(&self.stop) = Some(token.clone());
    }

    /// Lifts the pacing for good: no worker sleeps any more.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn lift(&self) {
        self.lifted.store(true, Ordering::SeqCst);
    }

    fn lifted(&self) -> bool {
        self.lifted.load(Ordering::SeqCst)
            || lock(&self.stop).as_ref().is_some_and(StopToken::is_stopped)
    }

    /// A new round: the peer's sleep budget is full again, and a debt it could not pay
    /// is forgiven (a round never pays for the one before past its budget).
    pub(crate) fn begin_round(&self) {
        if self.budget.is_none() {
            return;
        }
        let left = lock(&self.left).replace(self.budget.unwrap_or_default());
        let now = self.clock.now();
        if left == Some(Duration::ZERO) {
            for bucket in [&self.cpu, &self.own].into_iter().flatten() {
                lock(bucket).forgive(now);
            }
        }
    }

    /// Total time slept so far.
    pub(crate) fn slept(&self) -> Duration {
        *lock(&self.slept)
    }

    /// True when the caller, about to sleep `wait`, should release first: the last release
    /// is at least [`RELEASE_AFTER`] old, or the sleep itself is that long. Counted on the
    /// clock, not on the time slept, which adds up over the workers: many short sleeps at
    /// once would release several times per second, each a new listing of every folder.
    fn release_due(&self, wait: Duration) -> bool {
        if wait.is_zero() || self.lifted() {
            return false;
        }
        let mut released = lock(&self.released);
        let now = self.clock.now();
        if wait < RELEASE_AFTER && now.saturating_sub(*released) < RELEASE_AFTER {
            return false;
        }
        *released = now;
        true
    }

    /// True the first time it is called: the old-peer warning is given once.
    pub(crate) fn first_warning(&self) -> bool {
        !self.warned.swap(true, Ordering::SeqCst)
    }

    /// Before a round's intent, pays for the copies that will run urgent (they replace a
    /// file moved aside): `own` bytes on this side, `other` on the other side, at most
    /// [`PREPAY_MAX`] of each side's rate. Urgent copies then use this credit, and what
    /// they send past it is charged as it arrives, without sleeping. Holds nothing while
    /// it sleeps; a stop ends it.
    pub(crate) fn prepay(&self, own: u64, other: u64) {
        let now = self.clock.now();
        let mut wait = Duration::ZERO;
        let mut paid = (0, 0);
        for (bucket, bytes, slot) in [
            (&self.own, own, &mut paid.0),
            (&self.other, other, &mut paid.1),
        ] {
            if let Some(b) = bucket {
                let mut b = lock(b);
                let most = (b.rate * PREPAY_MAX.as_secs_f64()) as u64;
                *slot = bytes.min(most);
                wait = wait.max(b.charge(now, *slot as f64));
            }
        }
        *lock(&self.credit) = paid;
        if !wait.is_zero() {
            trace!(
                "limits",
                "paying {own} + {other} bytes of urgent copies: {wait:?}"
            );
        }
        self.pause(wait);
    }

    /// Bytes of an urgent copy: taken from the prepaid credit, the rest charged as debt.
    fn urgent(&self, bytes: u64) {
        let now = self.clock.now();
        let mut guard = lock(&self.credit);
        let (own, other) = &mut *guard;
        for (bucket, left) in [(&self.own, own), (&self.other, other)] {
            let used = bytes.min(*left);
            *left -= used;
            if let Some(b) = bucket
                && bytes > used
            {
                lock(b).charge_urgent(now, (bytes - used) as f64);
            }
        }
    }

    /// Sleeps `wait`, in slices, until a stop lifts the pacing; never more than the
    /// round's budget allows. No lock is held while sleeping.
    fn pause(&self, wait: Duration) {
        if wait.is_zero() || self.lifted() {
            return;
        }
        let wait = {
            let mut left = lock(&self.left);
            match left.as_mut() {
                Some(left) => {
                    let allowed = wait.min(*left);
                    *left -= allowed;
                    if allowed < wait {
                        trace!("limits", "the round's pacing budget is spent");
                    }
                    allowed
                }
                None => wait,
            }
        };
        let start = self.clock.now();
        let deadline = start + wait;
        loop {
            let now = self.clock.now();
            if now >= deadline || self.lifted() {
                break;
            }
            self.clock.sleep((deadline - now).min(SLICE));
        }
        *lock(&self.slept) += self.clock.now().saturating_sub(start);
    }

    /// A worker on the calling thread: calm or urgent (see the module comment).
    #[cfg(test)]
    pub(crate) fn worker(&self, calm: bool) -> Worker<'_> {
        Worker::new(Some(self), calm)
    }
}

/// Logical processors of this side (all of them: the share is of the whole machine).
fn processors() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Charges what one thread uses to its session's [`Pacer`], sleeps when the thread is calm
/// and the session in debt, and lowers the thread's priority while it is calm. A worker
/// without a pacer does nothing. Restores the thread's priority when dropped.
pub(crate) struct Worker<'p> {
    pacer: Option<&'p Pacer>,
    /// Drops what this worker's side holds open and can resolve again (the round's cached
    /// folder handles), before a long sleep.
    release: Option<&'p (dyn Fn() + Sync)>,
    /// The thread's CPU time at the last charge.
    seen: Option<Duration>,
    calm: bool,
    lowered: Option<os::Saved>,
}

impl<'p> Worker<'p> {
    /// A worker for `pacer`, if any.
    pub(crate) fn new(pacer: Option<&'p Pacer>, calm: bool) -> Self {
        let mut w = Self {
            pacer,
            release: None,
            seen: None,
            calm: false,
            lowered: None,
        };
        if let Some(p) = pacer {
            if p.cpu.is_some() {
                w.seen = os::thread_cpu();
            }
            w.set_calm(calm);
        }
        w
    }

    /// Calls `release` before a sleep when the last release is [`RELEASE_AFTER`] old or the
    /// sleep is that long (see the module comment).
    pub(crate) fn releasing(mut self, release: Option<&'p (dyn Fn() + Sync)>) -> Self {
        self.release = release;
        self
    }

    /// Sleeps `wait` on the pacer, releasing first when due.
    fn pause(&self, p: &Pacer, wait: Duration) {
        if let Some(release) = self.release
            && p.release_due(wait)
        {
            trace!("limits", "releasing cached folder handles before sleeping");
            release();
        }
        p.pause(wait);
    }

    /// A worker that does nothing.
    #[cfg(test)]
    pub(crate) fn none() -> Worker<'static> {
        Worker::new(None, false)
    }

    /// Calm (may sleep, low priority) or urgent (never sleeps, normal priority).
    pub(crate) fn set_calm(&mut self, calm: bool) {
        let Some(p) = self.pacer else { return };
        self.calm = calm;
        if p.limits.priority != Priority::Low {
            return;
        }
        if calm && self.lowered.is_none() {
            match os::lower() {
                Ok(saved) => self.lowered = Some(saved),
                Err(e) => trace!("limits", "priority not lowered: {e}"),
            }
        } else if !calm && let Some(saved) = self.lowered.take() {
            os::restore(saved);
        }
    }

    /// Charges the CPU time this thread used since the last charge.
    pub(crate) fn tick(&mut self) {
        let Some(p) = self.pacer else { return };
        let Some(cpu) = &p.cpu else { return };
        let Some(now_cpu) = os::thread_cpu() else {
            return;
        };
        let used = now_cpu.saturating_sub(self.seen.unwrap_or(now_cpu));
        self.seen = Some(now_cpu);
        self.charge_cpu(cpu, used);
    }

    fn charge_cpu(&self, bucket: &Mutex<Bucket>, used: Duration) {
        let Some(p) = self.pacer else { return };
        if !self.calm {
            lock(bucket).charge_urgent(p.clock.now(), used.as_secs_f64());
            return;
        }
        let wait = lock(bucket).charge(p.clock.now(), used.as_secs_f64());
        self.pause(p, wait);
    }

    /// Charges `bytes` of content read or written on this side (hashing).
    pub(crate) fn content(&mut self, bytes: u64) {
        let Some(p) = self.pacer else { return };
        let Some(own) = &p.own else { return };
        let wait = lock(own).charge(p.clock.now(), bytes as f64);
        if self.calm {
            self.pause(p, wait);
        }
    }

    /// Charges `bytes` of a copy: this side's bytes and the other side's. Urgent copies
    /// use what was paid before the round's intent and never sleep.
    pub(crate) fn transfer(&mut self, bytes: u64) {
        let Some(p) = self.pacer else { return };
        if !self.calm {
            p.urgent(bytes);
            return;
        }
        let now = p.clock.now();
        let mut wait = Duration::ZERO;
        for bucket in [&p.own, &p.other].into_iter().flatten() {
            wait = wait.max(lock(bucket).charge(now, bytes as f64));
        }
        self.pause(p, wait);
    }

    /// Pays any CPU debt now (a calm point with nothing held).
    pub(crate) fn settle(&mut self) {
        self.tick();
        let Some(p) = self.pacer else { return };
        if !self.calm {
            return;
        }
        if let Some(cpu) = &p.cpu {
            let wait = lock(cpu).debt(p.clock.now());
            self.pause(p, wait);
        }
    }

    #[cfg(test)]
    fn used(&mut self, cpu: Duration) {
        if let Some(bucket) = self.pacer.and_then(|p| p.cpu.as_ref()) {
            self.charge_cpu(bucket, cpu);
        }
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        if let Some(saved) = self.lowered.take() {
            os::restore(saved);
        }
    }
}

/// For a test: whether the calling thread's priority is lowered now (Windows: a second
/// background-mode request fails while the first one holds).
#[cfg(all(test, windows))]
pub(crate) fn thread_lowered() -> bool {
    match os::lower() {
        Ok(saved) => {
            os::restore(saved);
            false
        }
        Err(e) => e.raw_os_error() == Some(400),
    }
}

/// The peer's sleep budget per round for these options: [`PEER_BUDGET`], or a quarter of
/// the patience (15 × the idle timeout) when that is shorter. Zero when the peer has
/// nothing to pace.
pub(crate) fn peer_budget(options: &crate::SyncOptions) -> Duration {
    if !options.limits.paces() {
        return Duration::ZERO;
    }
    options.idle_timeout.map_or(PEER_BUDGET, |idle| {
        PEER_BUDGET.min(idle.saturating_mul(crate::wire::PATIENCE_FACTOR) / 4)
    })
}

/// The value of [`PEER_ENV`] for a peer started with these options, if it has limits.
pub(crate) fn peer_env(options: &crate::SyncOptions) -> Option<String> {
    (!options.limits.is_unlimited()).then(|| options.limits.to_env(peer_budget(options)))
}

/// The result of reading [`PEER_ENV`] in the peer.
pub(crate) fn peer_limits_from_env() -> Option<Result<(Limits, Duration), String>> {
    let value = std::env::var_os(PEER_ENV)?;
    Some(match value.to_str() {
        Some(text) => Limits::from_env(text),
        None => Err("not UTF-8".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A virtual clock: sleeping advances it.
    #[derive(Default)]
    struct Virtual(Mutex<Duration>);

    impl Clock for Virtual {
        fn now(&self) -> Duration {
            *lock(&self.0)
        }
        fn sleep(&self, d: Duration) {
            *lock(&self.0) += d;
        }
    }

    impl Virtual {
        fn advance(&self, d: Duration) {
            *lock(&self.0) += d;
        }
    }

    fn pacer(limits: Limits, processors: usize, budget: Option<Duration>) -> (Arc<Virtual>, Pacer) {
        let clock = Arc::new(Virtual::default());
        let p = Pacer::new(limits, clock.clone(), processors, true, budget);
        (clock, p)
    }

    fn rate(r: u64) -> Limits {
        Limits {
            max_rate: Some(r),
            ..Limits::default()
        }
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn a_rate_holds_after_the_first_second_of_burst() {
        let (clock, p) = pacer(rate(10 * MIB), 1, None);
        let mut w = p.worker(true);
        // 100 MiB in 256 KiB chunks: 1 s of burst, then 10 MiB/s.
        for _ in 0..400 {
            w.content(256 << 10);
        }
        let took = clock.now().as_secs_f64();
        assert!((took - 9.0).abs() < 0.05, "took {took}s");
    }

    #[test]
    fn idle_time_gives_back_at_most_one_second_of_burst() {
        let (clock, p) = pacer(rate(10 * MIB), 1, None);
        let mut w = p.worker(true);
        for _ in 0..80 {
            w.content(256 << 10); // 20 MiB: 1 s of debt after the burst
        }
        let busy = clock.now();
        clock.advance(Duration::from_secs(3600)); // a long idle
        let before = clock.now();
        for _ in 0..40 {
            w.content(256 << 10); // 10 MiB: exactly the burst, no wait
        }
        assert_eq!(clock.now(), before, "the burst after idle is free");
        w.content(10 * MIB);
        let waited = clock.now() - before;
        assert!(
            (waited.as_secs_f64() - 1.0).abs() < 0.01,
            "burst capped at one second: waited {waited:?} (first part {busy:?})"
        );
    }

    #[test]
    fn very_low_values_still_progress_in_short_sleeps() {
        // 1 MiB/s and 1% of one processor: every chunk waits, none for long.
        let limits = Limits {
            cpu: Some(0.01),
            max_rate: Some(MIN_RATE),
            ..Limits::default()
        };
        let (clock, p) = pacer(limits, 1, None);
        let mut w = p.worker(true);
        w.content(MIN_RATE); // the burst
        for _ in 0..8 {
            let before = clock.now();
            w.content(256 << 10);
            assert!(clock.now() - before <= Duration::from_millis(251));
        }
        // 2 ms of CPU at 10 ms per second: 0.2 s to wait at most.
        let before = clock.now();
        w.used(Duration::from_millis(10)); // the burst
        w.used(Duration::from_millis(2));
        assert!(clock.now() - before <= Duration::from_millis(201));
    }

    #[test]
    fn cpu_is_a_share_of_all_processors_shared_by_every_worker() {
        // 25% of 8 processors: 2 CPU-seconds per second for the whole session.
        let limits = Limits {
            cpu: Some(0.25),
            ..Limits::default()
        };
        let (clock, p) = pacer(limits, 8, None);
        let p = &p;
        // Four workers, each using 10 s of CPU in 10 ms steps, interleaved.
        let mut workers: Vec<_> = (0..4).map(|_| p.worker(true)).collect();
        for _ in 0..1000 {
            for w in &mut workers {
                w.used(Duration::from_millis(10));
            }
        }
        // 40 CPU-seconds at 2 per second, minus the 2 s burst: 19 s.
        let took = clock.now().as_secs_f64();
        assert!((took - 19.0).abs() < 0.1, "took {took}s");
    }

    #[test]
    fn cached_handles_are_released_once_per_second_of_sleep_and_never_by_urgent_work() {
        use std::sync::atomic::AtomicUsize;
        let (clock, p) = pacer(rate(MIB), 1, None);
        let released = AtomicUsize::new(0);
        let release = || {
            released.fetch_add(1, Ordering::SeqCst);
        };
        let count = || released.load(Ordering::SeqCst);
        // Urgent copies never sleep, so never release.
        let mut urgent = Worker::new(Some(&p), false).releasing(Some(&release));
        urgent.transfer(4 * MIB);
        drop(urgent);
        assert_eq!(count(), 0);
        // The burst is spent and 4 MiB of debt are owed: the first calm frame sleeps
        // past a second, so the cache goes before it.
        let mut calm = Worker::new(Some(&p), true).releasing(Some(&release));
        calm.transfer(1);
        assert_eq!(count(), 1);
        // Then 256 KiB frames sleep a quarter second each: one release per second slept.
        let start = clock.now();
        for _ in 0..16 {
            calm.transfer(MIB / 4);
        }
        assert_eq!(clock.now() - start, Duration::from_secs(4));
        assert!((3..=5).contains(&count()), "{} releases", count());
        // Short sleeps of many workers at once (little time passes, much is slept) do not
        // add up to more releases.
        assert!(p.release_due(RELEASE_AFTER));
        *lock(&p.slept) += Duration::from_secs(60);
        assert!(!p.release_due(Duration::from_millis(50)));
        // A lifted pacer sleeps no more, so releases no more.
        let before = count();
        p.lift();
        calm.transfer(8 * MIB);
        assert_eq!(count(), before);
    }

    #[test]
    fn urgent_workers_never_sleep_and_calm_ones_pay_their_debt() {
        let (clock, p) = pacer(rate(MIB), 1, None);
        let mut urgent = p.worker(false);
        urgent.content(50 * MIB);
        assert_eq!(clock.now(), Duration::ZERO, "an urgent worker never sleeps");
        let mut calm = p.worker(true);
        calm.content(1);
        assert!(clock.now() >= Duration::from_secs(48), "{:?}", clock.now());
    }

    #[test]
    fn urgent_copies_are_prepaid_before_the_intent_and_not_charged_again() {
        let (clock, p) = pacer(rate(MIB), 1, None);
        p.prepay(5 * MIB, 5 * MIB);
        // 5 MiB on each side: 4 s past the burst.
        assert!((clock.now().as_secs_f64() - 4.0).abs() < 0.01);
        let mut w = p.worker(false);
        w.transfer(5 * MIB);
        assert!(
            (clock.now().as_secs_f64() - 4.0).abs() < 0.01,
            "never asleep"
        );
        let mut calm = p.worker(true);
        let before = clock.now();
        calm.transfer(MIB);
        assert!(
            (clock.now() - before).as_secs_f64() <= 1.01,
            "urgent copies were not charged twice"
        );
    }

    #[test]
    fn a_claimed_size_buys_at_most_the_prepay_bound_and_real_bytes_are_charged() {
        // A peer claims 10 GiB of urgent copies at 1 MiB/s: 30 s of sleep, not hours.
        let (clock, p) = pacer(rate(MIB), 1, None);
        p.prepay(10 << 30, 10 << 30);
        let slept = clock.now();
        assert!(slept <= PREPAY_MAX, "slept {slept:?}");
        // It never sends them: nothing more is owed.
        let mut calm = p.worker(true);
        calm.transfer(MIB);
        assert!(clock.now() - slept <= Duration::from_millis(1010));
        // Bytes past the credit that do arrive are charged, and paid by calm work.
        let (clock, p) = pacer(rate(MIB), 1, None);
        p.prepay(2 * MIB, 2 * MIB);
        let mut urgent = p.worker(false);
        urgent.transfer(12 * MIB);
        let before = clock.now();
        let mut calm = p.worker(true);
        calm.transfer(1);
        assert!(
            clock.now() - before >= Duration::from_secs(9),
            "{:?}",
            clock.now() - before
        );
    }

    #[test]
    fn urgent_work_leaves_at_most_the_prepay_bound_of_debt() {
        // A 2 GiB replacement at 1 MiB/s: about 2 000 s owed, of which calm work pays 30 s.
        let (clock, p) = pacer(rate(MIB), 1, None);
        p.prepay(2 * MIB, 2 * MIB);
        let mut urgent = p.worker(false);
        urgent.transfer(2 << 30);
        drop(urgent);
        let before = clock.now();
        p.worker(true).transfer(1);
        let paid = clock.now() - before;
        assert!(
            paid >= PREPAY_MAX - Duration::from_secs(1)
                && paid <= PREPAY_MAX + Duration::from_millis(10),
            "paid {paid:?}"
        );
        // The same for the CPU urgent steps use.
        let limits = Limits {
            cpu: Some(0.5),
            ..Limits::default()
        };
        let (clock, p) = pacer(limits, 2, None);
        p.worker(false).used(Duration::from_secs(3600));
        let before = clock.now();
        p.worker(true).settle();
        let paid = clock.now() - before;
        assert!(
            paid <= PREPAY_MAX + Duration::from_millis(10),
            "paid {paid:?}"
        );
        assert!(paid >= PREPAY_MAX - Duration::from_secs(1), "paid {paid:?}");
    }

    #[test]
    fn a_copy_waits_for_the_slower_of_both_sides() {
        let (clock, p) = pacer(rate(2 * MIB), 1, None);
        let mut w = p.worker(true);
        // Both buckets at 2 MiB/s: 10 MiB of copies take 4 s after the 2 MiB burst.
        for _ in 0..40 {
            w.transfer(256 << 10);
        }
        assert!((clock.now().as_secs_f64() - 4.0).abs() < 0.01);
    }

    #[test]
    fn a_lift_ends_sleeps_and_stops_pacing() {
        let (clock, p) = pacer(rate(MIB), 1, None);
        let stop = StopToken::new();
        p.attach(&stop);
        let mut w = p.worker(true);
        w.content(10 * MIB);
        let paced = clock.now();
        assert!(paced >= Duration::from_secs(8));
        stop.stop();
        w.content(1000 * MIB);
        p.prepay(1000 * MIB, 1000 * MIB);
        assert_eq!(clock.now(), paced, "nothing sleeps after a stop");
    }

    #[test]
    fn a_stop_interrupts_a_sleep_within_one_slice() {
        let p = Arc::new(Pacer::controller(rate(MIN_RATE)));
        let stop = StopToken::new();
        p.attach(&stop);
        let worker = {
            let p = p.clone();
            std::thread::spawn(move || {
                let mut w = p.worker(true);
                let start = Instant::now();
                w.content(60 * MIN_RATE); // about a minute of debt
                start.elapsed()
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        stop.stop();
        let slept = worker.join().unwrap();
        assert!(slept < Duration::from_secs(2), "slept {slept:?}");
    }

    #[test]
    fn the_peer_sleeps_at_most_its_budget_per_round() {
        let (clock, p) = pacer(rate(MIB), 1, Some(Duration::from_secs(5)));
        p.begin_round();
        let mut w = p.worker(true);
        w.content(100 * MIB);
        assert_eq!(clock.now(), Duration::from_secs(5));
        w.content(100 * MIB);
        assert_eq!(clock.now(), Duration::from_secs(5), "budget spent");
        // The next round starts afresh: the unpaid debt is forgiven.
        p.begin_round();
        w.content(MIB);
        assert_eq!(clock.now(), Duration::from_secs(6));
    }

    #[test]
    fn no_limits_means_no_buckets_and_workers_that_do_nothing() {
        let (clock, p) = pacer(Limits::default(), 4, None);
        let mut w = p.worker(true);
        w.content(u64::MAX / 2);
        w.transfer(u64::MAX / 2);
        w.tick();
        w.settle();
        assert_eq!(clock.now(), Duration::ZERO);
        let mut none = Worker::none();
        none.content(1);
        none.tick();
    }

    #[test]
    fn the_environment_form_round_trips_and_is_strict() {
        let limits = Limits {
            cpu: Some(0.25),
            max_rate: Some(50 * MIB),
            priority: Priority::Low,
        };
        let text = limits.to_env(Duration::from_secs(30));
        assert_eq!(
            text,
            "v1;cpu=0.25;rate=52428800;priority=low;budget-ms=30000"
        );
        assert_eq!(
            Limits::from_env(&text),
            Ok((limits, Duration::from_secs(30)))
        );
        for bad in [
            "",
            "v2;cpu=0.5",
            "v1;cpu=2",
            "v1;cpu=0",
            "v1;cpu=1e-300",
            "v1;cpu=0.009",
            "v1;cpu=NaN",
            "v1;cpu=inf",
            "v1;rate=10",
            "v1;nice=5",
            "v1;priority=high",
            "v1;cpu",
            "v1;budget-ms=x",
        ] {
            assert!(Limits::from_env(bad).is_err(), "{bad:?}");
        }
        // A larger budget than the controller ever sends is cut to the constant.
        assert_eq!(
            Limits::from_env("v1;budget-ms=999999999").map(|(_, b)| b),
            Ok(PEER_BUDGET)
        );
    }

    #[test]
    fn validation_names_the_key() {
        let mut l = Limits {
            cpu: Some(1.5),
            ..Limits::default()
        };
        assert!(l.validate().unwrap_err().contains("limits.cpu"));
        l.cpu = Some(0.01);
        assert!(l.validate().is_ok());
        l.max_rate = Some(1000);
        assert!(l.validate().unwrap_err().contains("limits.max-rate"));
    }

    #[cfg(windows)]
    #[test]
    fn low_priority_is_restored_when_the_worker_goes_urgent_or_ends() {
        let p = Pacer::controller(Limits {
            priority: Priority::Low,
            ..Limits::default()
        });
        assert!(!thread_lowered());
        {
            let mut w = p.worker(true);
            assert!(thread_lowered(), "calm work runs in background mode");
            w.set_calm(false);
            assert!(!thread_lowered(), "urgent work runs at normal priority");
            w.set_calm(true);
            assert!(thread_lowered());
        }
        assert!(!thread_lowered(), "restored when the worker ends");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn low_priority_lowers_only_the_worker_thread() {
        use rustix::{process::getpriority_process, thread::gettid};
        let p = Pacer::peer(
            Limits {
                priority: Priority::Low,
                ..Limits::default()
            },
            PEER_BUDGET,
        );
        let before = getpriority_process(Some(gettid())).unwrap();
        let inside = std::thread::scope(|s| {
            s.spawn(|| {
                let _w = p.worker(true);
                getpriority_process(Some(gettid())).unwrap()
            })
            .join()
            .unwrap()
        });
        assert!(inside >= 10, "nice {inside}");
        assert_eq!(getpriority_process(Some(gettid())).unwrap(), before);
    }

    #[test]
    fn thread_cpu_time_is_measured_where_limits_run() {
        if cfg!(any(windows, target_os = "linux")) {
            let start = os::thread_cpu().expect("thread CPU time");
            let mut x = 0u64;
            let t = Instant::now();
            while t.elapsed() < Duration::from_millis(60) {
                x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
            }
            let used = os::thread_cpu().unwrap() - start;
            assert!(used >= Duration::from_millis(15), "{used:?}");
        }
    }
}
