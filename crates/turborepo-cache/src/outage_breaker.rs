use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::http;

const FAILURE_THRESHOLD: u8 = 3;
const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Generation(u64);

impl Generation {
    fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PermitRole {
    Request,
    Probe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PermitToken {
    generation: Generation,
    role: PermitRole,
}

/// A permit is valid only while its generation and role still match the phase
/// that issued it, so stale or mismatched permits cannot change recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Closed {
        generation: Generation,
        failures: u8,
    },
    Cooling {
        generation: Generation,
        until: Instant,
    },
    Probing {
        generation: Generation,
    },
}

impl Default for Phase {
    fn default() -> Self {
        Self::Closed {
            generation: Generation::default(),
            failures: 0,
        }
    }
}

#[derive(Default)]
struct State {
    phase: Phase,
    warned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    None,
    Outage { warn: bool },
    Recovered,
}

impl State {
    fn enter(&mut self, now: Instant) -> Option<PermitToken> {
        match self.phase {
            Phase::Closed { generation, .. } => Some(PermitToken {
                generation,
                role: PermitRole::Request,
            }),
            Phase::Cooling { generation, until } if now >= until => {
                self.phase = Phase::Probing { generation };
                Some(PermitToken {
                    generation,
                    role: PermitRole::Probe,
                })
            }
            Phase::Cooling { .. } | Phase::Probing { .. } => None,
        }
    }

    fn finish(&mut self, token: PermitToken, outage: bool, now: Instant) -> Effect {
        match (self.phase, token.role) {
            (
                Phase::Closed {
                    generation,
                    failures,
                },
                PermitRole::Request,
            ) if generation == token.generation => {
                if !outage {
                    self.phase = Phase::Closed {
                        generation,
                        failures: 0,
                    };
                    return Effect::None;
                }
                let failures = failures.saturating_add(1);
                if failures >= FAILURE_THRESHOLD {
                    self.begin_cooldown(generation, now)
                } else {
                    self.phase = Phase::Closed {
                        generation,
                        failures,
                    };
                    Effect::None
                }
            }
            (Phase::Probing { generation }, PermitRole::Probe)
                if generation == token.generation =>
            {
                if outage {
                    self.begin_cooldown(generation, now)
                } else {
                    self.phase = Phase::Closed {
                        generation: generation.next(),
                        failures: 0,
                    };
                    Effect::Recovered
                }
            }
            _ => Effect::None,
        }
    }

    fn cancel_probe(&mut self, token: PermitToken, now: Instant) {
        if let (Phase::Probing { generation }, PermitRole::Probe) = (self.phase, token.role)
            && generation == token.generation
        {
            self.phase = Phase::Cooling {
                generation,
                until: now + COOLDOWN,
            };
        }
    }

    fn begin_cooldown(&mut self, generation: Generation, now: Instant) -> Effect {
        self.phase = Phase::Cooling {
            generation: generation.next(),
            until: now + COOLDOWN,
        };
        let warn = !self.warned;
        self.warned = true;
        Effect::Outage { warn }
    }

    #[cfg(test)]
    fn expire_cooling(&mut self, now: Instant) {
        if let Phase::Cooling { until, .. } = &mut self.phase {
            *until = now;
        }
    }
}

#[derive(Default)]
pub(crate) struct OutageBreaker(Mutex<State>);

pub(crate) struct Permit<'a> {
    breaker: &'a OutageBreaker,
    token: PermitToken,
    completed: bool,
}

impl OutageBreaker {
    #[cfg(test)]
    pub(crate) fn expire_for_test(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.expire_cooling(Instant::now());
    }

    pub(crate) fn enter(&self) -> Option<Permit<'_>> {
        self.enter_at(Instant::now())
    }

    fn enter_at(&self, now: Instant) -> Option<Permit<'_>> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let token = state.enter(now)?;
        Some(Permit {
            breaker: self,
            token,
            completed: false,
        })
    }
}

impl Permit<'_> {
    pub(crate) fn finish(self, result: &Result<(), &http::Error>) {
        self.finish_at(result, Instant::now());
    }

    fn finish_at(mut self, result: &Result<(), &http::Error>, now: Instant) {
        let outage = result.as_ref().err().is_some_and(|err| err.is_outage());
        let effect = {
            let mut state = self.breaker.0.lock().unwrap_or_else(|e| e.into_inner());
            state.finish(self.token, outage, now)
        };
        self.completed = true;
        emit(effect);
    }

    #[cfg(test)]
    fn cancel_at(mut self, now: Instant) {
        self.completed = true;
        let mut state = self.breaker.0.lock().unwrap_or_else(|e| e.into_inner());
        state.cancel_probe(self.token, now);
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if self.completed || self.token.role != PermitRole::Probe {
            return;
        }
        let mut state = self.breaker.0.lock().unwrap_or_else(|e| e.into_inner());
        state.cancel_probe(self.token, Instant::now());
    }
}

fn emit(effect: Effect) {
    match effect {
        Effect::None => {}
        Effect::Outage { warn } => {
            if warn {
                turborepo_log::warn(
                    turborepo_log::Source::turbo(turborepo_log::Subsystem::Cache),
                    "Remote artifact cache is temporarily unavailable; retrying after a 30-second \
                     cooldown",
                )
                .emit();
            }
            tracing::debug!("remote artifact cache outage; backing off for 30 seconds");
        }
        Effect::Recovered => tracing::debug!("remote artifact cache recovered"),
    }
}

#[cfg(test)]
mod tests {
    use std::backtrace::Backtrace;

    use proptest::{prelude::*, test_runner::TestCaseError};

    use super::*;
    use crate::http::Error;

    fn outage() -> Error {
        Error::Connect
    }

    fn request(breaker: &OutageBreaker, result: &Result<(), &Error>, now: Instant) {
        breaker.enter_at(now).unwrap().finish_at(result, now);
    }

    fn trip(breaker: &OutageBreaker, now: Instant) {
        for _ in 0..FAILURE_THRESHOLD {
            request(breaker, &Err(&outage()), now);
        }
    }

    #[test]
    fn sustained_failures_probe_and_recover() {
        let breaker = OutageBreaker::default();
        let now = Instant::now();
        request(&breaker, &Err(&outage()), now);
        request(&breaker, &Ok(()), now);
        request(&breaker, &Err(&outage()), now);
        request(&breaker, &Err(&outage()), now);
        assert!(breaker.enter_at(now).is_some());
        request(&breaker, &Err(&outage()), now);
        assert!(breaker.enter_at(now).is_none());

        let probe_at = now + COOLDOWN;
        let probe = breaker.enter_at(probe_at).unwrap();
        assert!(breaker.enter_at(probe_at).is_none());
        probe.finish_at(&Err(&outage()), probe_at);
        assert!(breaker.enter_at(probe_at).is_none());

        let recovered_at = probe_at + COOLDOWN;
        request(&breaker, &Ok(()), recovered_at);
        assert!(breaker.enter_at(recovered_at).is_some());
    }

    #[test]
    fn non_outages_do_not_trip_and_close_a_probe() {
        let breaker = OutageBreaker::default();
        let now = Instant::now();
        let non_outages = [
            Error::InvalidTag(Backtrace::capture()),
            Error::ForbiddenRemoteCacheWrite,
            Error::InvalidDuration(Backtrace::capture()),
        ];
        for error in &non_outages {
            for _ in 0..10 {
                request(&breaker, &Err(error), now);
            }
        }
        assert!(breaker.enter_at(now).is_some());
        trip(&breaker, now);
        assert!(breaker.enter_at(now).is_none());
        let probe_at = now + COOLDOWN;
        request(&breaker, &Err(&non_outages[0]), probe_at);
        assert!(breaker.enter_at(probe_at).is_some());
    }

    #[test]
    fn timeout_and_connectivity_failures_trip_but_signature_errors_do_not() {
        let breaker = OutageBreaker::default();
        let now = Instant::now();
        request(&breaker, &Err(&Error::Timeout("hash".into())), now);
        request(
            &breaker,
            &Err(&Error::InvalidTag(Backtrace::capture())),
            now,
        );
        assert!(breaker.enter_at(now).is_some());
        trip(&breaker, now);
        assert!(breaker.enter_at(now).is_none());
    }

    #[test]
    fn only_one_worker_probes_after_cooldown() {
        let breaker = std::sync::Arc::new(OutageBreaker::default());
        trip(&breaker, Instant::now());
        breaker.expire_for_test();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(17));
        let workers: Vec<_> = (0..16)
            .map(|_| {
                let breaker = breaker.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let permit = breaker.enter();
                    barrier.wait();
                    permit.is_some()
                })
            })
            .collect();
        barrier.wait();
        barrier.wait();
        assert_eq!(
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .filter(|won| *won)
                .count(),
            1
        );
    }

    #[test]
    fn stale_workers_and_cancelled_probe_cannot_change_recovery() {
        let breaker = OutageBreaker::default();
        let now = Instant::now();
        let stale = breaker.enter_at(now).unwrap();
        trip(&breaker, now);
        stale.finish_at(&Ok(()), now);
        assert!(breaker.enter_at(now).is_none());

        let probe_at = now + COOLDOWN;
        drop(breaker.enter_at(probe_at).unwrap());
        assert!(breaker.enter_at(probe_at).is_none());

        breaker.expire_for_test();
        let recovered_at = Instant::now();
        let probe = breaker.enter_at(recovered_at).unwrap();
        probe.finish_at(&Ok(()), recovered_at);
        assert!(breaker.enter_at(recovered_at).is_some());
    }

    const SLOTS: usize = 6;
    const IMMEDIATE: usize = SLOTS;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Class {
        Ok,
        Connect,
        Timeout,
        InvalidTag,
        Forbidden,
        InvalidDuration,
    }

    impl Class {
        fn is_outage(self) -> bool {
            matches!(self, Self::Connect | Self::Timeout)
        }

        fn error(self) -> Option<Error> {
            match self {
                Self::Ok => None,
                Self::Connect => Some(Error::Connect),
                Self::Timeout => Some(Error::Timeout("hash".into())),
                Self::InvalidTag => Some(Error::InvalidTag(Backtrace::capture())),
                Self::Forbidden => Some(Error::ForbiddenRemoteCacheWrite),
                Self::InvalidDuration => Some(Error::InvalidDuration(Backtrace::capture())),
            }
        }
    }

    fn finish_with(permit: Permit<'_>, class: Class, now: Instant) {
        let error = class.error();
        let result = match &error {
            Some(error) => Err(error),
            None => Ok(()),
        };
        permit.finish_at(&result, now);
    }

    #[derive(Clone, Debug)]
    enum Step {
        Advance(u64),
        Request(Class),
        Hold { slot: u8 },
        Finish { slot: u8, class: Class },
        Cancel { slot: u8 },
        CancelProbe,
    }

    fn advance() -> impl Strategy<Value = u64> {
        let cooldown = COOLDOWN.as_millis() as u64;
        prop_oneof![
            3 => 0u64..2_000,
            3 => (cooldown - 100)..=(cooldown + 200),
            1 => 0u64..120_000,
        ]
    }

    fn classes() -> impl Strategy<Value = Class> {
        prop_oneof![
            3 => Just(Class::Ok),
            4 => Just(Class::Connect),
            2 => Just(Class::Timeout),
            1 => Just(Class::InvalidTag),
            1 => Just(Class::Forbidden),
            1 => Just(Class::InvalidDuration),
        ]
    }

    fn slots() -> impl Strategy<Value = u8> {
        0u8..(SLOTS as u8)
    }

    fn steps() -> impl Strategy<Value = Step> {
        prop_oneof![
            2 => advance().prop_map(Step::Advance),
            10 => classes().prop_map(Step::Request),
            4 => slots().prop_map(|slot| Step::Hold { slot }),
            5 => (slots(), classes()).prop_map(|(slot, class)| Step::Finish { slot, class }),
            1 => slots().prop_map(|slot| Step::Cancel { slot }),
            4 => Just(Step::CancelProbe),
        ]
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Kind {
        Request,
        Probe,
    }

    #[derive(Clone, Copy, Debug)]
    struct Grant {
        kind: Kind,
        window: u64,
        slot: usize,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Gate {
        Admitting,
        Cooling { until: Instant },
        Probing { slot: usize },
    }

    struct Oracle {
        gate: Gate,
        failures: u8,
        window: u64,
        live_probes: usize,
    }

    impl Oracle {
        fn new() -> Self {
            Self {
                gate: Gate::Admitting,
                failures: 0,
                window: 0,
                live_probes: 0,
            }
        }

        fn enter(&mut self, slot: usize, now: Instant) -> Option<Grant> {
            match self.gate {
                Gate::Admitting => Some(Grant {
                    kind: Kind::Request,
                    window: self.window,
                    slot,
                }),
                Gate::Cooling { until } if now >= until => {
                    assert_eq!(self.live_probes, 0, "second live recovery probe");
                    self.gate = Gate::Probing { slot };
                    self.live_probes = 1;
                    Some(Grant {
                        kind: Kind::Probe,
                        window: self.window,
                        slot,
                    })
                }
                Gate::Cooling { .. } | Gate::Probing { .. } => None,
            }
        }

        fn begin_cooldown(&mut self, now: Instant) {
            self.gate = Gate::Cooling {
                until: now + COOLDOWN,
            };
            self.window += 1;
            self.failures = 0;
        }

        fn finish(&mut self, grant: Grant, class: Class, now: Instant) -> bool {
            let outage = class.is_outage();
            match (self.gate, grant.kind) {
                (Gate::Admitting, Kind::Request) if grant.window == self.window => {
                    if outage {
                        self.failures = self.failures.saturating_add(1);
                        if self.failures >= FAILURE_THRESHOLD {
                            self.begin_cooldown(now);
                        }
                    } else {
                        self.failures = 0;
                    }
                    true
                }
                (Gate::Probing { slot }, Kind::Probe)
                    if grant.slot == slot && grant.window == self.window =>
                {
                    self.live_probes -= 1;
                    if outage {
                        self.begin_cooldown(now);
                    } else {
                        self.gate = Gate::Admitting;
                        self.window += 1;
                        self.failures = 0;
                    }
                    true
                }
                _ => false,
            }
        }

        fn cancel(&mut self, grant: Grant, now: Instant) -> bool {
            match (self.gate, grant.kind) {
                (Gate::Probing { slot }, Kind::Probe)
                    if grant.slot == slot && grant.window == self.window =>
                {
                    self.live_probes -= 1;
                    self.gate = Gate::Cooling {
                        until: now + COOLDOWN,
                    };
                    true
                }
                _ => false,
            }
        }
    }

    struct Held<'a> {
        permit: Permit<'a>,
        grant: Grant,
    }

    fn snapshot(breaker: &OutageBreaker) -> Phase {
        breaker.0.lock().unwrap_or_else(|e| e.into_inner()).phase
    }

    fn enter<'a>(
        breaker: &'a OutageBreaker,
        oracle: &mut Oracle,
        slot: usize,
        now: Instant,
    ) -> Result<Option<(Grant, Permit<'a>)>, TestCaseError> {
        let expected = oracle.enter(slot, now);
        let actual = breaker.enter_at(now);
        match (expected, actual) {
            (Some(grant), Some(permit)) => {
                let expected_role = match grant.kind {
                    Kind::Request => PermitRole::Request,
                    Kind::Probe => PermitRole::Probe,
                };
                if permit.token.role != expected_role {
                    return Err(TestCaseError::fail(format!(
                        "enter expected {expected_role:?} permit, got {:?}",
                        permit.token.role
                    )));
                }
                Ok(Some((grant, permit)))
            }
            (None, None) => Ok(None),
            (expected, actual) => Err(TestCaseError::fail(format!(
                "enter expected {}, got {}",
                expected.is_some(),
                actual.is_some()
            ))),
        }
    }

    fn settle_finish(
        breaker: &OutageBreaker,
        oracle: &mut Oracle,
        held: Held<'_>,
        class: Class,
        now: Instant,
    ) -> Result<bool, TestCaseError> {
        let before = snapshot(breaker);
        let Held { permit, grant } = held;
        let changed = oracle.finish(grant, class, now);
        finish_with(permit, class, now);
        if !changed {
            prop_assert_eq!(
                snapshot(breaker),
                before,
                "stale completion changed breaker state"
            );
        }
        Ok(changed)
    }

    fn settle_cancel(
        breaker: &OutageBreaker,
        oracle: &mut Oracle,
        held: Held<'_>,
        now: Instant,
    ) -> Result<(), TestCaseError> {
        let before = snapshot(breaker);
        let Held { permit, grant } = held;
        let changed = oracle.cancel(grant, now);
        permit.cancel_at(now);
        if !changed {
            prop_assert_eq!(
                snapshot(breaker),
                before,
                "stale cancellation changed breaker state"
            );
        }
        Ok(())
    }

    fn flush_re_admission<'a>(
        breaker: &'a OutageBreaker,
        oracle: &mut Oracle,
        handles: &mut [Option<Held<'a>>],
        now: Instant,
    ) -> Result<(), TestCaseError> {
        let mut admitted_at = now;
        match oracle.gate {
            Gate::Probing { slot } => {
                let held = handles[slot]
                    .take()
                    .ok_or_else(|| TestCaseError::fail("probe gate without a probe permit"))?;
                prop_assert!(
                    settle_finish(breaker, oracle, held, Class::Ok, now)?,
                    "live probe was stale"
                );
            }
            Gate::Cooling { until } => {
                admitted_at = now.max(until);
                let (grant, permit) =
                    enter(breaker, oracle, IMMEDIATE, admitted_at)?.ok_or_else(|| {
                        TestCaseError::fail("cooling breaker did not admit at deadline")
                    })?;
                prop_assert_eq!(grant.kind, Kind::Probe, "re-admission was not a probe");
                prop_assert!(
                    settle_finish(
                        breaker,
                        oracle,
                        Held { permit, grant },
                        Class::Ok,
                        admitted_at
                    )?,
                    "recovery probe was stale"
                );
            }
            Gate::Admitting => {}
        }
        prop_assert_eq!(oracle.gate, Gate::Admitting, "breaker did not recover");
        let (grant, permit) = enter(breaker, oracle, IMMEDIATE, admitted_at)?
            .ok_or_else(|| TestCaseError::fail("recovered breaker did not admit a request"))?;
        prop_assert_eq!(
            grant.kind,
            Kind::Request,
            "recovered breaker issued a probe"
        );
        prop_assert!(
            settle_finish(
                breaker,
                oracle,
                Held { permit, grant },
                Class::Ok,
                admitted_at
            )?,
            "recovered request was stale"
        );
        Ok(())
    }

    fn check_history<'a>(breaker: &'a OutageBreaker, steps: &[Step]) -> Result<(), TestCaseError> {
        let base = Instant::now();
        let mut elapsed = 0u64;
        let mut now = base;
        let mut oracle = Oracle::new();
        let mut handles: Vec<Option<Held<'a>>> = (0..SLOTS).map(|_| None).collect();

        for step in steps {
            match *step {
                Step::Advance(ms) => {
                    elapsed = elapsed.saturating_add(ms);
                    now = base + Duration::from_millis(elapsed);
                }
                Step::Request(class) => {
                    if let Some((grant, permit)) = enter(breaker, &mut oracle, IMMEDIATE, now)? {
                        prop_assert!(
                            settle_finish(
                                breaker,
                                &mut oracle,
                                Held { permit, grant },
                                class,
                                now
                            )?,
                            "fresh request was stale"
                        );
                    }
                }
                Step::Hold { slot } => {
                    let slot = slot as usize;
                    if handles[slot].is_some() {
                        continue;
                    }
                    if let Some((grant, permit)) = enter(breaker, &mut oracle, slot, now)? {
                        handles[slot] = Some(Held { permit, grant });
                    }
                }
                Step::Finish { slot, class } => {
                    if let Some(held) = handles[slot as usize].take() {
                        settle_finish(breaker, &mut oracle, held, class, now)?;
                    }
                }
                Step::Cancel { slot } => {
                    if let Some(held) = handles[slot as usize].take() {
                        settle_cancel(breaker, &mut oracle, held, now)?;
                    }
                }
                Step::CancelProbe => {
                    if let Some(slot) = handles.iter().position(|held| {
                        held.as_ref()
                            .is_some_and(|held| held.grant.kind == Kind::Probe)
                    }) && let Some(held) = handles[slot].take()
                    {
                        settle_cancel(breaker, &mut oracle, held, now)?;
                    }
                }
            }
        }

        flush_re_admission(breaker, &mut oracle, &mut handles, now)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn generated_outage_and_recovery_histories(
            history in proptest::collection::vec(steps(), 1..64),
        ) {
            let breaker = OutageBreaker::default();
            check_history(&breaker, &history)?;
        }
    }
}
