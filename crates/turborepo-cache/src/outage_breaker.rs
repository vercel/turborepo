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
}
