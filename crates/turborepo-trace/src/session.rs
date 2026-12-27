//! One trace operation's session: the repository facts and the graph's cache
//! transport, with the restore, select, save, and evict sequence in one place.

use std::{
    collections::HashMap,
    io::Write,
    time::{Duration, Instant},
};

use turborepo_cache::{AsyncCache, CacheOpts};
use turborepo_repository::toolchain::ProbeEnv;

use crate::{
    AffectedRequest, AffectedTests, CargoSelection, Changes, Error, LintRequest, Repo, WhyRequest,
    affected, affected_cargo_packages, explain, lint, transport, why,
};

/// What one trace operation reads of the repository (a [`Repo`]) and the
/// cache the graph travels through. Both `turbo trace` and `turbo run` select
/// from a `Session`, so they restore, save, and evict the graph under one
/// policy.
pub struct Session<'a> {
    repo: Repo<'a>,
    cache: Option<SessionCache<'a>>,
}

struct SessionCache<'a> {
    cache: &'a AsyncCache,
    opts: &'a CacheOpts,
}

impl<'a> Session<'a> {
    /// A session over the repository facts in `repo` with no cache: selection
    /// runs, and no graph travels or is evicted.
    pub fn new(repo: Repo<'a>) -> Self {
        Session { repo, cache: None }
    }

    /// The same session with turbo's cache for the graph's transport, and the
    /// cache limits the graph directory follows.
    pub fn with_cache(mut self, cache: &'a AsyncCache, opts: &'a CacheOpts) -> Self {
        self.cache = Some(SessionCache { cache, opts });
        self
    }

    /// The repository facts the selection reads.
    pub fn repo(&self) -> &Repo<'a> {
        &self.repo
    }

    /// Selects the tests a change affects ([`crate::affected`]).
    pub fn affected(&self, req: &AffectedRequest) -> Result<AffectedTests, Error> {
        affected(&self.repo, req)
    }

    /// Explains each named test ([`crate::explain`]).
    pub fn explain(
        &self,
        req: &AffectedRequest,
        tests: &[String],
        out: &mut dyn Write,
    ) -> Result<(), Error> {
        explain(&self.repo, req, tests, out)
    }

    /// Explains a selection or a test ([`crate::why`]).
    pub fn why(&self, req: &WhyRequest, out: &mut dyn Write) -> Result<i32, Error> {
        why(&self.repo, req, out)
    }

    /// Runs the lints ([`crate::lint`]).
    pub fn lint(&self, req: &LintRequest, out: &mut dyn Write) -> Result<i32, Error> {
        lint(&self.repo, req, out)
    }

    /// Selects the tests of a Cargo workspace
    /// ([`crate::affected_cargo_packages`]).
    pub fn affected_cargo_packages(
        &self,
        members: &HashMap<String, String>,
        excluded: &[String],
        base: Option<String>,
        head: Option<String>,
        probe_env: &ProbeEnv,
    ) -> Result<Option<CargoSelection>, Error> {
        affected_cargo_packages(&self.repo, members, excluded, base, head, probe_env)
    }

    /// Restores the graph for `changes`, runs `select`, saves the graph, and
    /// evicts old copies, in that order. Restore and save happen only for a
    /// selection that names `changes` and a cache that allows the action; a
    /// failure to transport never fails the selection. A selection error stops
    /// before save and evict.
    pub async fn select<T, E>(
        &self,
        changes: Option<&Changes>,
        select: impl FnOnce(&Self) -> Result<T, E>,
    ) -> Result<T, E> {
        self.select_if(changes, |session| {
            select(session).map(|value| (value, true))
        })
        .await
    }

    /// Like [`Self::select`], with the closure reporting whether the restored
    /// graph was refreshed and should be saved under the current head.
    pub async fn select_if<T, E>(
        &self,
        changes: Option<&Changes>,
        select: impl FnOnce(&Self) -> Result<(T, bool), E>,
    ) -> Result<T, E> {
        self.restore(changes).await;
        let started = Instant::now();
        let (selected, save) = turborepo_blocking::block_in_place(|| select(self))?;
        if save {
            self.save(changes, started).await;
        }
        self.evict();
        Ok(selected)
    }

    async fn restore(&self, changes: Option<&Changes>) {
        let Some(cache) = &self.cache else { return };
        let Some(changes) = changes else { return };
        if !(cache.opts.cache.local.read || cache.opts.cache.remote.read) {
            return;
        }
        let candidates = transport::candidates(self.repo.root, self.repo.scm, changes);
        match transport::restore(self.repo.root, cache.cache, &candidates).await {
            Ok(Some(restored)) => turborepo_stdio::stderrln!("turbo trace: {restored}"),
            Ok(None) => {}
            Err(error) => {
                turborepo_stdio::stderrln!("turbo trace: {error}; building the graph from scratch")
            }
        }
    }

    async fn save(&self, changes: Option<&Changes>, started: Instant) {
        let Some(cache) = &self.cache else { return };
        if changes.is_none() {
            return;
        }
        if !(cache.opts.cache.local.write || cache.opts.cache.remote.write) {
            return;
        }
        if !transport::should_save() {
            return;
        }
        let Some(sha) = transport::head(self.repo.root) else {
            return;
        };
        let duration = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match transport::save(self.repo.root, cache.cache, &sha, duration).await {
            Ok(true) => {
                turborepo_stdio::stderrln!("turbo trace: put the graph of {sha} into the cache")
            }
            Ok(false) => {}
            Err(error) => turborepo_stdio::stderrln!("turbo trace: {error}"),
        }
    }

    fn evict(&self) {
        let Some(cache) = &self.cache else { return };
        let max_age: Option<Duration> = cache.opts.cache_max_age;
        let max_size = cache.opts.cache_max_size;
        if max_age.is_some() || max_size.is_some() {
            crate::evict_graph(self.repo.root.as_std_path(), max_age, max_size);
        }
    }
}
