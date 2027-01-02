use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use reqwest::{RequestBuilder, Response, StatusCode, header::RETRY_AFTER};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep, timeout_at},
};

use crate::Error;

const MIN_SLEEP_TIME_SECS: u64 = 2;
const MAX_SLEEP_TIME_SECS: u64 = 10;
const RETRY_MAX: u32 = 2;
const MAX_RETRY_ELAPSED: Duration = Duration::from_secs(20);

/// Shared cooldown for artifact requests from one APIClient/team/token.
/// In-flight requests may complete after another request publishes a 429
/// cooldown.
#[derive(Clone, Default)]
pub(crate) struct RateLimit(Arc<Mutex<Option<Instant>>>);

fn retry_after(response: &Response, now: SystemTime) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    let duration = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
        date.signed_duration_since(chrono::DateTime::<chrono::Utc>::from(now))
            .to_std()
            .ok()?
    };
    Some(duration.min(Duration::from_secs(MAX_SLEEP_TIME_SECS)))
}

fn backoff(retry_count: u32) -> Duration {
    Duration::from_secs(
        2_u64
            .pow(retry_count)
            .clamp(MIN_SLEEP_TIME_SECS, MAX_SLEEP_TIME_SECS),
    )
}

/// A request's place in one team's artifact cooldown: the cooldown it checks
/// before every send, and the point at which waiting for it stops being worth
/// the delay.
struct Cooldown {
    rate_limit: RateLimit,
    deadline: Instant,
}

impl Cooldown {
    fn new(rate_limit: RateLimit) -> Self {
        let deadline = Instant::now() + MAX_RETRY_ELAPSED;
        Self {
            rate_limit,
            deadline,
        }
    }

    /// Waits out a cooldown another request published, and reports false when
    /// the cooldown outlasts the deadline. The lock is released before the next
    /// send, so a request already in flight when a 429 arrives cannot be
    /// recalled.
    async fn wait(&self) -> bool {
        loop {
            let Ok(gate) = timeout_at(self.deadline, self.rate_limit.0.lock()).await else {
                return false;
            };
            let Some(until) = *gate else {
                return true;
            };
            if until <= Instant::now() {
                return true;
            }
            drop(gate);
            if until >= self.deadline {
                return false;
            }
            sleep(until.saturating_duration_since(Instant::now())).await;
        }
    }

    /// Publishes a cooldown for every request that shares this one.
    async fn publish(&self, delay: Duration) {
        let until = Instant::now() + delay;
        let mut gate = self.rate_limit.0.lock().await;
        *gate = Some(gate.map_or(until, |previous| previous.max(until)));
    }
}

#[derive(Debug)]
enum RetryFailure<E> {
    Immediate(E),
    TooManyFailures(E),
    RateLimitWaitExceeded,
}

/// Sends a request and retries it until `RETRY_MAX` attempts are spent or the
/// answer is not retryable. Transport errors retry as `strategy` allows.
///
/// A request that passes a `RateLimit` belongs to one team's artifact traffic.
/// It checks the shared cooldown before each send and publishes a 429's own
/// cooldown for the requests that follow. A request already in flight when a
/// 429 arrives cannot be recalled, and a 429 publishes its cooldown even for a
/// body that cannot be replayed. 5xx and transport errors use ordinary backoff
/// and never extend a shared cooldown. The elapsed budget bounds that waiting
/// and the retries after it, not an in-flight HTTP send, which is subject to
/// the request's timeout, if one was configured. A request without a
/// `RateLimit` shares every other rule and has no cooldown wait to bound.
///
/// A builder that cannot be cloned, because its body is a stream, is sent once.
pub(crate) async fn make_request(
    request_builder: RequestBuilder,
    strategy: RetryStrategy,
    rate_limit: Option<RateLimit>,
) -> Result<Response, Error> {
    let mut request_builder = Some(request_builder);
    let result = execute_with_retry(
        strategy,
        rate_limit,
        || {
            // A request builder can fail to clone for two reasons:
            // - the URL given was given as a string and isn't a valid URL this can be
            //   mitigated by constructing requests with pre-parsed URLs via Url::parse
            // - the request body is a stream, in this case we'll just send the one request
            //   we have
            if let Some(builder) = request_builder.as_ref().and_then(RequestBuilder::try_clone) {
                Some((true, builder.send()))
            } else {
                request_builder
                    .take()
                    .map(|builder| (false, builder.send()))
            }
        },
        RetryStrategy::should_retry,
        SystemTime::now,
    )
    .await;

    match result {
        Ok(response) => Ok(response),
        Err(RetryFailure::Immediate(err)) => Err(err.into()),
        Err(RetryFailure::TooManyFailures(err)) => Err(Error::TooManyFailures(Box::new(err))),
        Err(RetryFailure::RateLimitWaitExceeded) => Err(Error::RateLimitWaitExceeded),
    }
}

async fn execute_with_retry<E, SendFut>(
    strategy: RetryStrategy,
    rate_limit: Option<RateLimit>,
    mut next_attempt: impl FnMut() -> Option<(bool, SendFut)>,
    mut should_retry_error: impl FnMut(&RetryStrategy, &E) -> bool,
    mut system_now: impl FnMut() -> SystemTime,
) -> Result<Response, RetryFailure<E>>
where
    SendFut: std::future::Future<Output = Result<Response, E>>,
{
    let cooldown = rate_limit.map(Cooldown::new);
    let mut last_response = None;
    let mut last_error = None;

    for retry_count in 0..RETRY_MAX {
        if let Some(cooldown) = &cooldown
            && !cooldown.wait().await
        {
            return exhausted(last_response, last_error);
        }

        let Some((can_retry, send)) = next_attempt() else {
            return exhausted(last_response, last_error);
        };
        let response = send.await;

        if let (Some(cooldown), Ok(response)) = (&cooldown, &response)
            && response.status() == StatusCode::TOO_MANY_REQUESTS
        {
            let delay = retry_after(response, system_now()).unwrap_or(backoff(retry_count));
            cooldown.publish(delay).await;
        }

        match response {
            Ok(response) => {
                let status = response.status();
                if !can_retry
                    || retry_count + 1 == RETRY_MAX
                    || !RetryStrategy::should_retry_status(status)
                {
                    return Ok(response);
                }
                last_response = Some(response);
                last_error = None;
                if status == StatusCode::TOO_MANY_REQUESTS && cooldown.is_some() {
                    continue;
                }
            }
            Err(err) => {
                if !can_retry || !should_retry_error(&strategy, &err) {
                    return Err(RetryFailure::Immediate(err));
                }
                last_error = Some(err);
                last_response = None;
            }
        }

        let sleep_for = backoff(retry_count);
        if let Some(cooldown) = &cooldown
            && Instant::now() + sleep_for >= cooldown.deadline
        {
            return exhausted(last_response, last_error);
        }
        sleep(sleep_for).await;
    }

    exhausted(last_response, last_error)
}

/// The answer to give when the attempts or the wait budget run out: the last
/// response the server sent, the last transport error, or, for a request that
/// waited on a cooldown, the fact that the wait outlasted the budget.
fn exhausted<E>(response: Option<Response>, error: Option<E>) -> Result<Response, RetryFailure<E>> {
    if let Some(response) = response {
        Ok(response)
    } else if let Some(error) = error {
        Err(RetryFailure::TooManyFailures(error))
    } else {
        Err(RetryFailure::RateLimitWaitExceeded)
    }
}

/// A retry strategy. Note that error statuses and TOO_MANY_REQUESTS are always
/// retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryStrategy {
    /// Retry in the case of connection issues, but ignore timeouts.
    Connection,
    /// Retry in the case of connection issues and timeouts.
    Timeout,
}

impl RetryStrategy {
    fn should_retry_status(status: StatusCode) -> bool {
        status == StatusCode::TOO_MANY_REQUESTS
            || (status.is_server_error() && status != StatusCode::NOT_IMPLEMENTED)
    }

    fn should_retry_parts(
        &self,
        status: Option<StatusCode>,
        is_connect: bool,
        is_timeout: bool,
    ) -> bool {
        if status.is_some_and(Self::should_retry_status) {
            return true;
        }

        match self {
            RetryStrategy::Connection => is_connect,
            RetryStrategy::Timeout => is_timeout,
        }
    }

    fn should_retry(&self, error: &reqwest::Error) -> bool {
        self.should_retry_parts(error.status(), error.is_connect(), error.is_timeout())
    }
}

#[cfg(test)]
mod test {
    use std::{
        assert_matches,
        collections::VecDeque,
        sync::{Arc, Mutex as StdMutex},
        time::{Duration, SystemTime},
    };

    use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
    use proptest::prelude::*;
    use reqwest::{Response, StatusCode, header::RETRY_AFTER};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
        time::Instant,
    };

    use crate::{
        Error,
        retry::{
            MAX_RETRY_ELAPSED, MAX_SLEEP_TIME_SECS, MIN_SLEEP_TIME_SECS, RETRY_MAX, RateLimit,
            RetryFailure, RetryStrategy, execute_with_retry, make_request, retry_after,
        },
    };

    /// Independent test-side backoff schedule (ms) for attempts `0..RETRY_MAX`:
    /// `2^0` and `2^1` seconds clamped to `[MIN_SLEEP_TIME_SECS,
    /// MAX_SLEEP_TIME_SECS]`.
    const EXPECTED_BACKOFF_MS: [u64; RETRY_MAX as usize] = [2_000, 2_000];

    const DEFAULT_RETRY_AFTER_CASES: u32 = 256;
    const DEFAULT_RETRY_LOOP_CASES: u32 = 256;
    const DEFAULT_CONCURRENT_CASES: u32 = 128;
    const EXTENDED_RETRY_LOOP_CASES: u32 = 1024;
    const EXTENDED_CONCURRENT_CASES: u32 = 512;

    fn fixed_epoch() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777)
    }

    fn synthetic_response(
        status: StatusCode,
        retry_after_header: Option<&[u8]>,
        body: &'static str,
    ) -> Response {
        let mut builder = http::Response::builder().status(status);
        if let Some(value) = retry_after_header {
            builder = builder.header(RETRY_AFTER, http::HeaderValue::from_bytes(value).unwrap());
        }
        Response::from(builder.body(body).unwrap())
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct SyntheticError {
        status: Option<StatusCode>,
        is_connect: bool,
        is_timeout: bool,
    }

    fn synthetic_should_retry(strategy: &RetryStrategy, err: &SyntheticError) -> bool {
        strategy.should_retry_parts(err.status, err.is_connect, err.is_timeout)
    }

    fn run_paused<F, T>(future: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(future)
    }

    fn format_rfc2822_offset(base: SystemTime, delta_secs: i64, tz_offset_secs: i32) -> String {
        let dt = DateTime::<Utc>::from(base) + TimeDelta::seconds(delta_secs);
        let offset = FixedOffset::east_opt(tz_offset_secs).unwrap();
        dt.with_timezone(&offset).to_rfc2822()
    }

    #[test]
    fn retry_after_regressions_and_boundaries() {
        let now = fixed_epoch();
        let max_sleep = Duration::from_secs(MAX_SLEEP_TIME_SECS);
        let max_u64 = u64::MAX.to_string();

        for (header, expected) in [
            (Some(b"0".as_slice()), Some(Duration::ZERO)),
            (Some(b"4".as_slice()), Some(Duration::from_secs(4))),
            (Some(b"10".as_slice()), Some(max_sleep)),
            (Some(b"11".as_slice()), Some(max_sleep)),
            (Some(b"1000000".as_slice()), Some(max_sleep)),
            (Some(max_u64.as_bytes()), Some(max_sleep)),
            (
                Some(b"Sun, 06 Nov 1994 08:49:37 GMT".as_slice()),
                Some(Duration::ZERO),
            ),
            (
                Some(b"Sun, 06 Nov 1994 08:49:42 GMT".as_slice()),
                Some(Duration::from_secs(5)),
            ),
            (
                Some(b"Sun, 06 Nov 1994 08:50:37 GMT".as_slice()),
                Some(max_sleep),
            ),
            (
                Some(b"Sun, 06 Nov 1994 10:49:43 +0200".as_slice()),
                Some(Duration::from_secs(6)),
            ),
            (Some(b"Sun, 06 Nov 1994 08:49:32 GMT".as_slice()), None),
            (Some(b"invalid".as_slice()), None),
            (Some(b"".as_slice()), None),
            (Some(b"-1".as_slice()), None),
            (Some(b"\xff".as_slice()), None),
            (None, None),
        ] {
            let response = synthetic_response(StatusCode::TOO_MANY_REQUESTS, header, "");
            assert_eq!(retry_after(&response, now), expected, "header={header:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_policy_matrix_matches_status_replayability_and_cooldown_rules() {
        let cases: &[(StatusCode, Option<&[u8]>, bool, u64)] = &[
            (StatusCode::OK, None, false, 0),
            (StatusCode::NO_CONTENT, None, false, 0),
            (StatusCode::BAD_REQUEST, None, false, 0),
            (StatusCode::UNAUTHORIZED, None, false, 0),
            (StatusCode::FORBIDDEN, None, false, 0),
            (StatusCode::NOT_FOUND, None, false, 0),
            (StatusCode::NOT_IMPLEMENTED, None, false, 0),
            (StatusCode::TOO_MANY_REQUESTS, Some(b"0"), true, 0),
            (StatusCode::TOO_MANY_REQUESTS, Some(b"4"), true, 4),
            (
                StatusCode::TOO_MANY_REQUESTS,
                Some(b"30"),
                true,
                MAX_SLEEP_TIME_SECS,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                None,
                true,
                MIN_SLEEP_TIME_SECS,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                Some(b"Sun, 06 Nov 1994 08:49:32 GMT"),
                true,
                MIN_SLEEP_TIME_SECS,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                None,
                true,
                MIN_SLEEP_TIME_SECS,
            ),
            (StatusCode::BAD_GATEWAY, None, true, MIN_SLEEP_TIME_SECS),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some(b"10"),
                true,
                MIN_SLEEP_TIME_SECS,
            ),
            (StatusCode::GATEWAY_TIMEOUT, None, true, MIN_SLEEP_TIME_SECS),
            (
                StatusCode::from_u16(599).unwrap(),
                None,
                true,
                MIN_SLEEP_TIME_SECS,
            ),
        ];

        for shared in [false, true] {
            for replayable in [false, true] {
                for &(status, header, retryable_status, shared_delay_secs) in cases {
                    let start = Instant::now();
                    let rate_limit = shared.then(RateLimit::default);
                    let mut calls = 0usize;

                    let response = execute_with_retry::<SyntheticError, _>(
                        RetryStrategy::Timeout,
                        rate_limit.clone(),
                        || {
                            calls += 1;
                            let resp = synthetic_response(status, header, "status body");
                            Some((replayable, async move { Ok(resp) }))
                        },
                        synthetic_should_retry,
                        || fixed_epoch() + start.elapsed(),
                    )
                    .await
                    .unwrap();

                    let expected_calls = if replayable && retryable_status {
                        RETRY_MAX as usize
                    } else {
                        1
                    };
                    let expected_elapsed_secs = if expected_calls == 1 {
                        0
                    } else if shared && status == StatusCode::TOO_MANY_REQUESTS {
                        shared_delay_secs
                    } else {
                        MIN_SLEEP_TIME_SECS
                    };

                    assert_eq!(
                        calls, expected_calls,
                        "status={status} header={header:?} shared={shared} replayable={replayable}"
                    );
                    assert_eq!(response.status(), status);
                    assert_eq!(response.text().await.unwrap(), "status body");
                    assert_eq!(
                        start.elapsed(),
                        Duration::from_secs(expected_elapsed_secs),
                        "elapsed mismatch: status={status} header={header:?} shared={shared} \
                         replayable={replayable}"
                    );

                    if let Some(limit) = rate_limit {
                        let stored = *limit.0.lock().await;
                        if status == StatusCode::TOO_MANY_REQUESTS {
                            let expected_until = start
                                + Duration::from_secs(expected_elapsed_secs)
                                + Duration::from_secs(shared_delay_secs);
                            assert_eq!(
                                stored,
                                Some(expected_until),
                                "cooldown mismatch: header={header:?} replayable={replayable}"
                            );
                        } else {
                            assert!(
                                stored.is_none(),
                                "non-429 status {status} must not publish a cooldown"
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transport_error_retries_respect_strategy_and_exhaustion() {
        let error_cases = [
            SyntheticError {
                status: None,
                is_connect: true,
                is_timeout: false,
            },
            SyntheticError {
                status: None,
                is_connect: false,
                is_timeout: true,
            },
            SyntheticError {
                status: Some(StatusCode::SERVICE_UNAVAILABLE),
                is_connect: false,
                is_timeout: false,
            },
            SyntheticError {
                status: Some(StatusCode::TOO_MANY_REQUESTS),
                is_connect: false,
                is_timeout: false,
            },
            SyntheticError {
                status: Some(StatusCode::NOT_IMPLEMENTED),
                is_connect: false,
                is_timeout: false,
            },
            SyntheticError {
                status: Some(StatusCode::BAD_REQUEST),
                is_connect: false,
                is_timeout: false,
            },
            SyntheticError {
                status: None,
                is_connect: false,
                is_timeout: false,
            },
        ];

        for strategy in [RetryStrategy::Connection, RetryStrategy::Timeout] {
            for shared in [false, true] {
                for replayable in [false, true] {
                    for err in error_cases {
                        let start = Instant::now();
                        let rate_limit = shared.then(RateLimit::default);
                        let mut calls = 0usize;

                        let result = execute_with_retry(
                            strategy,
                            rate_limit.clone(),
                            || {
                                calls += 1;
                                Some((replayable, async move { Err(err) }))
                            },
                            synthetic_should_retry,
                            || fixed_epoch() + start.elapsed(),
                        )
                        .await;

                        let retryable = match err.status {
                            Some(StatusCode::TOO_MANY_REQUESTS)
                            | Some(StatusCode::SERVICE_UNAVAILABLE) => true,
                            _ => match strategy {
                                RetryStrategy::Connection => err.is_connect,
                                RetryStrategy::Timeout => err.is_timeout,
                            },
                        };

                        if replayable && retryable {
                            assert_eq!(calls, RETRY_MAX as usize);
                            assert_matches!(
                                result,
                                Err(RetryFailure::TooManyFailures(actual)) if actual == err
                            );
                            let expected_elapsed =
                                Duration::from_millis(EXPECTED_BACKOFF_MS.iter().copied().sum());
                            assert_eq!(start.elapsed(), expected_elapsed);
                        } else {
                            assert_eq!(calls, 1);
                            assert_matches!(
                                result,
                                Err(RetryFailure::Immediate(actual)) if actual == err
                            );
                            assert_eq!(start.elapsed(), Duration::ZERO);
                        }

                        if let Some(limit) = rate_limit {
                            assert!(
                                limit.0.lock().await.is_none(),
                                "transport errors must never publish a cooldown"
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_exhaustion_boundaries_prevent_extra_sends() {
        // Pre-existing cooldown exactly at deadline fails fast with zero sends.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            *rate_limit.0.lock().await = Some(start + MAX_RETRY_ELAPSED);
            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(rate_limit),
                || {
                    calls += 1;
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await;
            assert_matches!(result, Err(RetryFailure::RateLimitWaitExceeded));
            assert_eq!(calls, 0);
            assert_eq!(start.elapsed(), Duration::ZERO);
        }

        // Pre-existing cooldown 1ms before deadline waits and sends once.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            let wait = MAX_RETRY_ELAPSED - Duration::from_millis(1);
            *rate_limit.0.lock().await = Some(start + wait);
            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(rate_limit),
                || {
                    calls += 1;
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            assert_eq!(result.status(), StatusCode::OK);
            assert_eq!(calls, 1);
            assert_eq!(start.elapsed(), wait);
        }

        // Cooldown extended past deadline while waiting aborts with zero sends.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            *rate_limit.0.lock().await = Some(start + Duration::from_secs(12));
            let extender_limit = rate_limit.clone();
            let extender = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(11)).await;
                *extender_limit.0.lock().await = Some(start + Duration::from_secs(21));
            });

            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(rate_limit),
                || {
                    calls += 1;
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await;
            extender.await.unwrap();
            assert_matches!(result, Err(RetryFailure::RateLimitWaitExceeded));
            assert_eq!(calls, 0);
            assert_eq!(start.elapsed(), Duration::from_secs(12));
        }

        // 429 after waiting whose Retry-After pushes cooldown past deadline returns
        // the 429 without sending a second attempt.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            *rate_limit.0.lock().await = Some(start + Duration::from_secs(15));
            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(rate_limit.clone()),
                || {
                    calls += 1;
                    Some((true, async {
                        Ok(synthetic_response(
                            StatusCode::TOO_MANY_REQUESTS,
                            Some(b"6"),
                            "throttled",
                        ))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            assert_eq!(result.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(calls, 1);
            assert_eq!(start.elapsed(), Duration::from_secs(15));
            assert_eq!(
                *rate_limit.0.lock().await,
                Some(start + Duration::from_secs(21))
            );
        }

        // 503 after waiting where backoff reaches deadline returns the 503
        // immediately without sleeping or retrying.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            *rate_limit.0.lock().await = Some(start + Duration::from_secs(18));
            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(rate_limit),
                || {
                    calls += 1;
                    Some((true, async {
                        Ok(synthetic_response(
                            StatusCode::SERVICE_UNAVAILABLE,
                            None,
                            "down",
                        ))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            assert_eq!(result.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(calls, 1);
            assert_eq!(start.elapsed(), Duration::from_secs(18));
        }

        // Retryable transport error whose backoff reaches deadline returns
        // TooManyFailures immediately without sleeping or retrying.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            *rate_limit.0.lock().await = Some(start + Duration::from_secs(18));
            let timeout_err = SyntheticError {
                status: None,
                is_connect: false,
                is_timeout: true,
            };
            let mut calls = 0usize;
            let result = execute_with_retry(
                RetryStrategy::Timeout,
                Some(rate_limit),
                || {
                    calls += 1;
                    Some((true, async move { Err(timeout_err) }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await;
            assert_matches!(
                result,
                Err(RetryFailure::TooManyFailures(err)) if err == timeout_err
            );
            assert_eq!(calls, 1);
            assert_eq!(start.elapsed(), Duration::from_secs(18));
        }

        // Non-replayable request blocked by cooldown >= deadline never sends.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            *rate_limit.0.lock().await = Some(start + MAX_RETRY_ELAPSED);
            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Connection,
                Some(rate_limit),
                || {
                    calls += 1;
                    Some((false, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await;
            assert_matches!(result, Err(RetryFailure::RateLimitWaitExceeded));
            assert_eq!(calls, 0);
        }

        // Holding the rate-limit lock past the deadline times out with zero sends.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            let held = rate_limit.0.clone().lock_owned().await;
            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(rate_limit),
                || {
                    calls += 1;
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await;
            drop(held);
            assert_matches!(result, Err(RetryFailure::RateLimitWaitExceeded));
            assert_eq!(calls, 0);
            assert_eq!(start.elapsed(), MAX_RETRY_ELAPSED);
        }

        // RFC 2822 Retry-After is evaluated against the current clock on each attempt.
        {
            let start = Instant::now();
            let rate_limit = RateLimit::default();
            // 5s after fixed_epoch(); attempt 1 gets it at t=0 -> waits 5s,
            // attempt 2 gets the same header at t=5s -> delta 0s.
            let header = format_rfc2822_offset(fixed_epoch(), 5, 0);
            let mut calls = 0usize;
            let result = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(rate_limit.clone()),
                || {
                    calls += 1;
                    let value = header.clone();
                    Some((true, async move {
                        Ok(synthetic_response(
                            StatusCode::TOO_MANY_REQUESTS,
                            Some(value.as_bytes()),
                            "date-limited",
                        ))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            assert_eq!(result.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(calls, RETRY_MAX as usize);
            assert_eq!(start.elapsed(), Duration::from_secs(5));
            assert_eq!(
                *rate_limit.0.lock().await,
                Some(start + Duration::from_secs(5))
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shared_cooldown_is_monotonic_and_isolated_from_independent_keys() {
        let start = Instant::now();
        let shared_key = RateLimit::default();
        let independent_key = RateLimit::default();

        // Request A publishes a 9s cooldown at t=0 (non-replayable so it sends once).
        let response = execute_with_retry::<SyntheticError, _>(
            RetryStrategy::Timeout,
            Some(shared_key.clone()),
            || {
                Some((false, async {
                    Ok(synthetic_response(
                        StatusCode::TOO_MANY_REQUESTS,
                        Some(b"9"),
                        "",
                    ))
                }))
            },
            synthetic_should_retry,
            || fixed_epoch() + start.elapsed(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            *shared_key.0.lock().await,
            Some(start + Duration::from_secs(9))
        );

        // Concurrent actors start while the 9s cooldown is active:
        // - In-flight style shorter 429 publishes Retry-After: 2 at t=1s (must not
        //   shorten cooldown below 9s).
        // - Waiter on shared key arrives at t=2s (must wait until t=9s).
        // - Request on independent key arrives at t=2s (must send at t=2s).
        // - Unshared request arrives at t=2s (must send at t=2s).
        let shorter_key = shared_key.clone();
        let shorter_publisher = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let cooldown = crate::retry::Cooldown::new(shorter_key);
            cooldown.publish(Duration::from_secs(2)).await;
            cooldown.publish(Duration::ZERO).await;
        });

        let waiter_key = shared_key.clone();
        let shared_waiter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut sent_at = None;
            let resp = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(waiter_key),
                || {
                    sent_at = Some(start.elapsed());
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            (resp.status(), sent_at.unwrap())
        });

        let independent_actor = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut sent_at = None;
            let resp = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(independent_key),
                || {
                    sent_at = Some(start.elapsed());
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            (resp.status(), sent_at.unwrap())
        });

        let unshared_actor = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut sent_at = None;
            let resp = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                None,
                || {
                    sent_at = Some(start.elapsed());
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            (resp.status(), sent_at.unwrap())
        });

        shorter_publisher.await.unwrap();
        let (waiter_status, waiter_sent_at) = shared_waiter.await.unwrap();
        let (indep_status, indep_sent_at) = independent_actor.await.unwrap();
        let (unshared_status, unshared_sent_at) = unshared_actor.await.unwrap();

        assert_eq!(waiter_status, StatusCode::OK);
        assert_eq!(waiter_sent_at, Duration::from_secs(9));
        assert_eq!(indep_status, StatusCode::OK);
        assert_eq!(indep_sent_at, Duration::from_secs(2));
        assert_eq!(unshared_status, StatusCode::OK);
        assert_eq!(unshared_sent_at, Duration::from_secs(2));
        assert_eq!(
            *shared_key.0.lock().await,
            Some(start + Duration::from_secs(9))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_known_cooldown_before_initial_send() {
        // Keep the runtime runnable so its paused clock advances only when
        // explicitly requested, even while the HTTP driver is waiting on I/O.
        let keep_running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let keep_running_task = keep_running.clone();
        let keepalive = tokio::spawn(async move {
            while keep_running_task.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (first_received_tx, first_received_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            let mut first_received_tx = Some(first_received_tx);
            let mut release_rx = Some(release_rx);
            let mut count = 0;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                count += 1;
                let number = count;
                let tx = requests_tx.clone();
                let release = if number == 1 { release_rx.take() } else { None };
                let signal = if number == 1 {
                    first_received_tx.take()
                } else {
                    None
                };
                tokio::spawn(async move {
                    let mut buffer = [0; 4096];
                    let _ = stream.read(&mut buffer).await.unwrap();
                    tx.send(number).unwrap();
                    if let Some(signal) = signal {
                        let _ = signal.send(());
                    }
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    let reply = if number == 1 {
                        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Length: \
                         0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    stream.write_all(reply.as_bytes()).await.unwrap();
                });
            }
        });

        let http = crate::APIClient::build_http_client(None).unwrap();
        let rate_limit = RateLimit::default();
        let first = tokio::spawn(make_request(
            http.get(&url),
            RetryStrategy::Timeout,
            Some(rate_limit.clone()),
        ));
        first_received_rx.await.unwrap();
        assert_eq!(requests_rx.recv().await, Some(1));
        release_tx.send(()).unwrap();
        for _ in 0..1000 {
            if rate_limit.0.lock().await.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(rate_limit.0.lock().await.is_some());
        let second = tokio::spawn(make_request(
            http.get(&url),
            RetryStrategy::Timeout,
            Some(rate_limit.clone()),
        ));
        let independent = tokio::spawn(make_request(
            http.get(&url),
            RetryStrategy::Timeout,
            Some(RateLimit::default()),
        ));
        assert_eq!(requests_rx.recv().await, Some(2));
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(requests_rx.try_recv().is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..1000 {
            if first.is_finished() && second.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(first.is_finished() && second.is_finished());
        assert_eq!(independent.await.unwrap().unwrap().status(), StatusCode::OK);
        assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);
        assert_eq!(second.await.unwrap().unwrap().status(), StatusCode::OK);
        assert_eq!(requests_rx.recv().await, Some(3));
        assert_eq!(requests_rx.recv().await, Some(4));
        server.abort();
        keep_running.store(false, std::sync::atomic::Ordering::Relaxed);
        keepalive.await.unwrap();
    }

    #[tokio::test]
    async fn successful_requests_share_a_key_without_serializing_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (first_received_tx, first_received_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut first_stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 4096];
            let _ = first_stream.read(&mut buffer).await.unwrap();
            first_received_tx.send(()).unwrap();
            let (mut second_stream, _) = listener.accept().await.unwrap();
            let _ = second_stream.read(&mut buffer).await.unwrap();
            second_stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            release_rx.await.unwrap();
            first_stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let http = crate::APIClient::build_http_client(None).unwrap();
        let limit = RateLimit::default();
        let first = tokio::spawn(make_request(
            http.get(&url),
            RetryStrategy::Timeout,
            Some(limit.clone()),
        ));
        first_received_rx.await.unwrap();
        let second = tokio::spawn(make_request(
            http.get(&url),
            RetryStrategy::Timeout,
            Some(limit.clone()),
        ));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), second)
                .await
                .expect("second request was serialized")
                .unwrap()
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert!(!first.is_finished());
        assert!(limit.0.lock().await.is_none());
        release_tx.send(()).unwrap();
        assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn scopes_artifact_cooldowns_to_client_team_slug_and_token() {
        let http = crate::APIClient::build_http_client(None).unwrap();
        let client = crate::APIClient::new_with_client(
            http.clone(),
            "http://localhost",
            None,
            None,
            "test",
            false,
        );
        let other_client =
            crate::APIClient::new_with_client(http, "http://localhost", None, None, "test", false);
        let token = turborepo_secret::Credential::from("one".to_string());
        let other_token = turborepo_secret::Credential::from("two".to_string());

        let limit = client.artifact_rate_limit(&token, Some("team"), Some("slug"));
        let cloned = client
            .clone()
            .artifact_rate_limit(&token, Some("team"), Some("slug"));
        let distinct_keys = [
            client.artifact_rate_limit(&other_token, Some("team"), Some("slug")),
            client.artifact_rate_limit(&token, Some("other-team"), Some("slug")),
            client.artifact_rate_limit(&token, Some("team"), Some("other-slug")),
            client.artifact_rate_limit(&token, Some("team"), None),
            other_client.artifact_rate_limit(&token, Some("team"), Some("slug")),
        ];

        let start = Instant::now();
        // Publish a budget-exceeding cooldown on `limit`: a cloned client with the
        // same key must observe it (0 sends), while every distinct key sends at t=0.
        *limit.0.lock().await = Some(start + MAX_RETRY_ELAPSED);

        let mut cloned_calls = 0usize;
        let cloned_result = execute_with_retry::<SyntheticError, _>(
            RetryStrategy::Timeout,
            Some(cloned),
            || {
                cloned_calls += 1;
                Some((true, async {
                    Ok(synthetic_response(StatusCode::OK, None, "ok"))
                }))
            },
            synthetic_should_retry,
            || fixed_epoch() + start.elapsed(),
        )
        .await;
        assert_matches!(cloned_result, Err(RetryFailure::RateLimitWaitExceeded));
        assert_eq!(cloned_calls, 0);

        for key in distinct_keys {
            let mut calls = 0usize;
            let resp = execute_with_retry::<SyntheticError, _>(
                RetryStrategy::Timeout,
                Some(key),
                || {
                    calls += 1;
                    Some((true, async {
                        Ok(synthetic_response(StatusCode::OK, None, "ok"))
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(calls, 1);
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test]
    async fn artifact_preflight_uses_the_same_coordinator() {
        use crate::CacheClient;

        let mock = httpmock::MockServer::start_async().await;
        let options = mock
            .mock_async(|when, then| {
                when.method(httpmock::Method::OPTIONS)
                    .path("/v8/artifacts/hash");
                then.status(429).header("Retry-After", "0");
            })
            .await;
        let get = mock
            .mock_async(|when, then| {
                when.method(httpmock::Method::GET)
                    .path("/v8/artifacts/hash");
                then.status(200);
            })
            .await;
        let client = crate::APIClient::new_with_client(
            crate::APIClient::build_http_client(None).unwrap(),
            mock.base_url(),
            None,
            None,
            "test",
            true,
        );
        let token = turborepo_secret::Credential::from("token".to_string());
        let response = client
            .fetch_artifact("hash", &token, Some("team_one"), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        options.assert_calls_async(2).await;
        get.assert_calls_async(1).await;
        assert!(
            client
                .artifact_rate_limit(&token, Some("team_one"), None)
                .0
                .lock()
                .await
                .is_some()
        );
        assert!(
            client
                .artifact_rate_limit(&token, Some("team_two"), None)
                .0
                .lock()
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn non_replayable_429_still_publishes_cooldown() {
        let mock = httpmock::MockServer::start_async().await;
        let request = mock
            .mock_async(|when, then| {
                when.method(httpmock::Method::POST);
                then.status(429)
                    .header("Retry-After", "4")
                    .body("status body");
            })
            .await;
        let body = reqwest::Body::wrap_stream(tokio_stream::once(Ok::<_, std::io::Error>(
            bytes::Bytes::from_static(b"upload"),
        )));
        let rate_limit = RateLimit::default();
        let response = make_request(
            reqwest::Client::new().post(mock.url("/")).body(body),
            RetryStrategy::Connection,
            Some(rate_limit.clone()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.text().await.unwrap(), "status body");
        assert!(rate_limit.0.lock().await.unwrap() > Instant::now());
        request.assert_calls_async(1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_wait_does_not_send_a_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let rate_limit = RateLimit::default();
        *rate_limit.0.lock().await = Some(Instant::now() + MAX_RETRY_ELAPSED);
        let result = make_request(
            reqwest::Client::new().get(url),
            RetryStrategy::Timeout,
            Some(rate_limit),
        )
        .await;

        assert_matches!(result, Err(Error::RateLimitWaitExceeded));
        match listener.accept() {
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Ok((_, peer)) => {
                panic!("expected zero queued connections, got connection from {peer}")
            }
            Err(err) => panic!("unexpected accept error: {err}"),
        }
    }

    async fn spawn_stalled_server() -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        tokio::sync::mpsc::UnboundedReceiver<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (accepted_tx, accepted_rx) = tokio::sync::mpsc::unbounded_channel();
        let (closed_tx, closed_rx) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let accepted_tx = accepted_tx.clone();
                let closed_tx = closed_tx.clone();
                tokio::spawn(async move {
                    let mut buffer = [0; 1024];
                    let bytes_read = stream.read(&mut buffer).await.unwrap();
                    assert!(bytes_read > 0, "expected HTTP request bytes");
                    let _ = accepted_tx.send(());
                    // Keep the socket open without replying until the client
                    // drops it on timeout.
                    loop {
                        match stream.read(&mut buffer).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                    let _ = closed_tx.send(());
                });
            }
        });
        (url, accepted_rx, closed_rx, server)
    }

    #[tokio::test(start_paused = true)]
    async fn handles_too_many_failures() {
        // Keep the runtime runnable so paused time advances only when driven,
        // preventing timers from firing while loopback TCP I/O is pending.
        let keep_running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let keep_running_task = keep_running.clone();
        let keepalive = tokio::spawn(async move {
            while keep_running_task.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
        });

        let (url, mut accepted_rx, mut closed_rx, server) = spawn_stalled_server().await;
        let request_timeout = Duration::from_secs(1);
        let client = reqwest::Client::builder()
            .timeout(request_timeout)
            .build()
            .unwrap();
        let start = Instant::now();
        let req = tokio::spawn(make_request(client.get(&url), RetryStrategy::Timeout, None));

        for attempt in 0..RETRY_MAX {
            accepted_rx.recv().await.unwrap();
            tokio::time::advance(request_timeout + Duration::from_millis(1)).await;
            closed_rx.recv().await.unwrap();
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_millis(
                EXPECTED_BACKOFF_MS[attempt as usize] + 1,
            ))
            .await;
        }

        match req.await.unwrap() {
            Err(Error::TooManyFailures(err)) => {
                assert!(err.is_timeout(), "expected timeout error, got {err}");
            }
            other => panic!("expected TooManyFailures(timeout), got {other:?}"),
        }
        assert!(
            accepted_rx.try_recv().is_err(),
            "expected exactly RETRY_MAX attempts"
        );
        let min_expected = request_timeout * RETRY_MAX
            + Duration::from_millis(EXPECTED_BACKOFF_MS.iter().copied().sum());
        assert!(start.elapsed() >= min_expected);

        server.abort();
        keep_running.store(false, std::sync::atomic::Ordering::Relaxed);
        keepalive.await.unwrap();
    }

    #[tokio::test]
    async fn handles_connection_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);

        // Windows retries TCP SYN on refused loopback ports for ~1-2s before
        // returning WSAECONNREFUSED; a shorter connect_timeout fires first and
        // marks the error as both a connect error and a timeout.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let err = client.get(url).send().await.unwrap_err();
        assert!(
            err.is_connect() && !err.is_timeout(),
            "expected connection refused error, got {err}"
        );
        assert!(RetryStrategy::Connection.should_retry(&err));
        assert!(!RetryStrategy::Timeout.should_retry(&err));
    }

    #[tokio::test(start_paused = true)]
    async fn handles_connection_timeout_retries() {
        // Keep the runtime runnable so paused time advances only when driven,
        // preventing timers from firing while loopback TCP I/O is pending.
        let keep_running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let keep_running_task = keep_running.clone();
        let keepalive = tokio::spawn(async move {
            while keep_running_task.load(std::sync::atomic::Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
        });

        let (url, mut accepted_rx, mut closed_rx, server) = spawn_stalled_server().await;
        let request_timeout = Duration::from_secs(1);
        let client = reqwest::Client::builder()
            .timeout(request_timeout)
            .build()
            .unwrap();
        let req = tokio::spawn(make_request(
            client.get(&url),
            RetryStrategy::Connection,
            None,
        ));

        accepted_rx.recv().await.unwrap();
        tokio::time::advance(request_timeout + Duration::from_millis(1)).await;
        closed_rx.recv().await.unwrap();

        match req.await.unwrap() {
            Err(Error::ReqwestError(err)) => {
                assert!(err.is_timeout(), "expected timeout error, got {err}");
                assert!(RetryStrategy::Timeout.should_retry(&err));
                assert!(!RetryStrategy::Connection.should_retry(&err));
            }
            other => panic!("expected immediate ReqwestError, got {other:?}"),
        }
        assert!(
            accepted_rx.try_recv().is_err(),
            "expected exactly one attempt without retry"
        );

        server.abort();
        keep_running.store(false, std::sync::atomic::Ordering::Relaxed);
        keepalive.await.unwrap();
    }

    #[derive(Clone, Debug)]
    enum RetryAfterCase {
        Missing,
        Integer(u64),
        Rfc2822 {
            delta_secs: i64,
            tz_offset_secs: i32,
        },
        Invalid(String),
    }

    fn retry_after_case_strategy() -> impl Strategy<Value = RetryAfterCase> {
        prop_oneof![
            Just(RetryAfterCase::Missing),
            prop_oneof![0_u64..=20, 21_u64..=1_000_000, Just(u64::MAX)]
                .prop_map(RetryAfterCase::Integer),
            (
                prop_oneof![-60_i64..=-1, Just(0_i64), 1_i64..=20, 21_i64..=600],
                prop_oneof![
                    Just(0_i32),
                    Just(-18_000_i32),
                    Just(7_200_i32),
                    Just(19_800_i32)
                ],
            )
                .prop_map(|(delta_secs, tz_offset_secs)| RetryAfterCase::Rfc2822 {
                    delta_secs,
                    tz_offset_secs,
                }),
            prop_oneof![
                Just(String::new()),
                Just("-1".to_string()),
                Just("-42".to_string()),
                Just("not-a-date".to_string()),
                Just("2026-01-01T00:00:00Z".to_string()),
                "[a-zA-Z]{1,12}",
            ]
            .prop_map(RetryAfterCase::Invalid),
        ]
    }

    #[derive(Clone, Copy, Debug)]
    enum ScriptedRetryAfter {
        None,
        Seconds(u64),
        /// Whole seconds relative to `fixed_epoch()`.
        HttpDateEpochOffsetSecs(i64),
        Invalid,
    }

    impl ScriptedRetryAfter {
        fn header_bytes(self) -> Option<Vec<u8>> {
            match self {
                ScriptedRetryAfter::None => None,
                ScriptedRetryAfter::Seconds(secs) => Some(secs.to_string().into_bytes()),
                ScriptedRetryAfter::HttpDateEpochOffsetSecs(offset_secs) => {
                    Some(format_rfc2822_offset(fixed_epoch(), offset_secs, 0).into_bytes())
                }
                ScriptedRetryAfter::Invalid => Some(b"invalid".to_vec()),
            }
        }

        fn oracle_delay_ms(self, now_ms: u64) -> Option<u64> {
            let max_ms = MAX_SLEEP_TIME_SECS * 1000;
            match self {
                ScriptedRetryAfter::None | ScriptedRetryAfter::Invalid => None,
                ScriptedRetryAfter::Seconds(secs) => Some(secs.saturating_mul(1000).min(max_ms)),
                ScriptedRetryAfter::HttpDateEpochOffsetSecs(offset_secs) => {
                    let target_ms = i128::from(offset_secs) * 1000;
                    let delta_ms = target_ms - i128::from(now_ms);
                    if delta_ms < 0 {
                        None
                    } else {
                        Some((delta_ms as u64).min(max_ms))
                    }
                }
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum ScriptedOutcome {
        Response {
            status: u16,
            retry_after: ScriptedRetryAfter,
        },
        Error(SyntheticError),
    }

    #[derive(Clone, Copy, Debug)]
    struct ScriptedAttempt {
        in_flight_ms: u64,
        outcome: ScriptedOutcome,
    }

    #[derive(Clone, Debug)]
    struct SingleRequestCase {
        strategy: RetryStrategy,
        shared: bool,
        initial_cooldown_ms: Option<u64>,
        replayable: bool,
        attempts: Vec<ScriptedAttempt>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ExpectedResult {
        Response(u16),
        Immediate(SyntheticError),
        TooManyFailures(SyntheticError),
        RateLimitWaitExceeded,
    }

    fn scripted_retry_after_strategy() -> impl Strategy<Value = ScriptedRetryAfter> {
        prop_oneof![
            Just(ScriptedRetryAfter::None),
            prop_oneof![0_u64..=15, Just(60_u64), Just(u64::MAX)]
                .prop_map(ScriptedRetryAfter::Seconds),
            (-5_i64..=35).prop_map(ScriptedRetryAfter::HttpDateEpochOffsetSecs),
            Just(ScriptedRetryAfter::Invalid),
        ]
    }

    fn scripted_status_strategy() -> impl Strategy<Value = u16> {
        prop_oneof![
            Just(200),
            Just(400),
            Just(403),
            Just(404),
            Just(429),
            Just(429),
            Just(500),
            Just(501),
            Just(503),
            Just(504),
        ]
    }

    fn synthetic_error_strategy() -> impl Strategy<Value = SyntheticError> {
        (
            prop_oneof![
                Just(None),
                Just(Some(StatusCode::BAD_REQUEST)),
                Just(Some(StatusCode::TOO_MANY_REQUESTS)),
                Just(Some(StatusCode::NOT_IMPLEMENTED)),
                Just(Some(StatusCode::SERVICE_UNAVAILABLE)),
            ],
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(|(status, is_connect, is_timeout)| SyntheticError {
                status,
                is_connect,
                is_timeout,
            })
    }

    fn scripted_attempt_strategy() -> impl Strategy<Value = ScriptedAttempt> {
        (
            prop_oneof![Just(0_u64), 1_u64..=12_000, Just(20_000_u64)],
            prop_oneof![
                (scripted_status_strategy(), scripted_retry_after_strategy()).prop_map(
                    |(status, retry_after)| ScriptedOutcome::Response {
                        status,
                        retry_after,
                    }
                ),
                synthetic_error_strategy().prop_map(ScriptedOutcome::Error),
            ],
        )
            .prop_map(|(in_flight_ms, outcome)| ScriptedAttempt {
                in_flight_ms,
                outcome,
            })
    }

    fn single_request_case_strategy() -> impl Strategy<Value = SingleRequestCase> {
        (
            prop_oneof![
                Just(RetryStrategy::Connection),
                Just(RetryStrategy::Timeout)
            ],
            any::<bool>(),
            prop::option::of(prop_oneof![
                Just(0_u64),
                1_u64..=19_999,
                Just(19_999_u64),
                Just(20_000_u64),
                20_001_u64..=25_000,
            ]),
            any::<bool>(),
            proptest::collection::vec(scripted_attempt_strategy(), 3..=3),
        )
            .prop_map(
                |(strategy, shared, initial_cooldown_ms, replayable, attempts)| SingleRequestCase {
                    strategy,
                    shared,
                    initial_cooldown_ms,
                    replayable,
                    attempts,
                },
            )
    }

    fn oracle_is_retryable_status(status: u16) -> bool {
        status == 429 || ((500..=599).contains(&status) && status != 501)
    }

    fn oracle_is_retryable_error(strategy: RetryStrategy, err: SyntheticError) -> bool {
        if err
            .status
            .is_some_and(|status| oracle_is_retryable_status(status.as_u16()))
        {
            return true;
        }
        match strategy {
            RetryStrategy::Connection => err.is_connect,
            RetryStrategy::Timeout => err.is_timeout,
        }
    }

    fn simulate_single_request(
        case: &SingleRequestCase,
    ) -> (ExpectedResult, Vec<u64>, Option<u64>, u64) {
        let deadline_ms = MAX_RETRY_ELAPSED.as_millis() as u64;
        let mut now_ms = 0_u64;
        let mut cooldown_until = if case.shared {
            case.initial_cooldown_ms
        } else {
            None
        };
        let mut send_times = Vec::new();
        let mut last_response = None;
        let mut last_error = None;

        for attempt_idx in 0..RETRY_MAX {
            if case.shared
                && let Some(until) = cooldown_until
                && until > now_ms
            {
                if until >= deadline_ms {
                    break;
                }
                now_ms = until;
            }

            send_times.push(now_ms);
            let attempt = case.attempts[attempt_idx as usize];
            now_ms += attempt.in_flight_ms;

            match attempt.outcome {
                ScriptedOutcome::Response {
                    status,
                    retry_after,
                } => {
                    if case.shared && status == 429 {
                        let delay_ms = retry_after
                            .oracle_delay_ms(now_ms)
                            .unwrap_or(EXPECTED_BACKOFF_MS[attempt_idx as usize]);
                        let until = now_ms + delay_ms;
                        cooldown_until = Some(cooldown_until.map_or(until, |prev| prev.max(until)));
                    }
                    if !case.replayable
                        || attempt_idx + 1 == RETRY_MAX
                        || !oracle_is_retryable_status(status)
                    {
                        return (
                            ExpectedResult::Response(status),
                            send_times,
                            cooldown_until,
                            now_ms,
                        );
                    }
                    last_response = Some(status);
                    last_error = None;
                    if status == 429 && case.shared {
                        continue;
                    }
                }
                ScriptedOutcome::Error(err) => {
                    if !case.replayable || !oracle_is_retryable_error(case.strategy, err) {
                        return (
                            ExpectedResult::Immediate(err),
                            send_times,
                            cooldown_until,
                            now_ms,
                        );
                    }
                    last_error = Some(err);
                    last_response = None;
                }
            }

            let sleep_ms = EXPECTED_BACKOFF_MS[attempt_idx as usize];
            if case.shared && now_ms + sleep_ms >= deadline_ms {
                break;
            }
            now_ms += sleep_ms;
        }

        let expected = if let Some(status) = last_response {
            ExpectedResult::Response(status)
        } else if let Some(err) = last_error {
            ExpectedResult::TooManyFailures(err)
        } else {
            ExpectedResult::RateLimitWaitExceeded
        };
        (expected, send_times, cooldown_until, now_ms)
    }

    fn check_single_request_case(case: &SingleRequestCase) -> Result<(), TestCaseError> {
        let (expected_result, expected_sends, expected_cooldown, expected_elapsed) =
            simulate_single_request(case);

        let (actual_result, actual_sends, actual_cooldown, actual_elapsed) = run_paused(async {
            let start = Instant::now();
            let rate_limit = if case.shared {
                let limit = RateLimit::default();
                if let Some(ms) = case.initial_cooldown_ms {
                    *limit.0.lock().await = Some(start + Duration::from_millis(ms));
                }
                Some(limit)
            } else {
                None
            };

            let mut queue: VecDeque<ScriptedAttempt> = case.attempts.iter().copied().collect();
            let mut sends = Vec::new();
            let replayable = case.replayable;

            let result = execute_with_retry(
                case.strategy,
                rate_limit.clone(),
                || {
                    let attempt = queue
                        .pop_front()
                        .expect("retry loop must not exceed scripted attempts");
                    sends.push(start.elapsed().as_millis() as u64);
                    Some((replayable, async move {
                        if attempt.in_flight_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(attempt.in_flight_ms)).await;
                        }
                        match attempt.outcome {
                            ScriptedOutcome::Response {
                                status,
                                retry_after,
                            } => {
                                let header = retry_after.header_bytes();
                                Ok(synthetic_response(
                                    StatusCode::from_u16(status).unwrap(),
                                    header.as_deref(),
                                    "body",
                                ))
                            }
                            ScriptedOutcome::Error(err) => Err(err),
                        }
                    }))
                },
                synthetic_should_retry,
                || fixed_epoch() + start.elapsed(),
            )
            .await;

            let actual_result = match result {
                Ok(resp) => ExpectedResult::Response(resp.status().as_u16()),
                Err(RetryFailure::Immediate(err)) => ExpectedResult::Immediate(err),
                Err(RetryFailure::TooManyFailures(err)) => ExpectedResult::TooManyFailures(err),
                Err(RetryFailure::RateLimitWaitExceeded) => ExpectedResult::RateLimitWaitExceeded,
            };
            let actual_cooldown = match rate_limit {
                Some(limit) => (*limit.0.lock().await)
                    .map(|instant| instant.duration_since(start).as_millis() as u64),
                None => None,
            };
            (
                actual_result,
                sends,
                actual_cooldown,
                start.elapsed().as_millis() as u64,
            )
        });

        // Universal invariants independent of step simulation.
        prop_assert!(actual_sends.len() <= RETRY_MAX as usize);
        if !case.replayable {
            prop_assert!(actual_sends.len() <= 1);
        }
        if case.shared {
            if case
                .initial_cooldown_ms
                .is_some_and(|ms| ms >= MAX_RETRY_ELAPSED.as_millis() as u64)
            {
                prop_assert!(actual_sends.is_empty());
                prop_assert_eq!(&actual_result, &ExpectedResult::RateLimitWaitExceeded);
            }
            if let Some(initial) = case.initial_cooldown_ms {
                prop_assert!(actual_cooldown.is_some_and(|final_ms| final_ms >= initial));
            }
        }

        prop_assert_eq!(actual_result, expected_result);
        prop_assert_eq!(actual_sends, expected_sends);
        prop_assert_eq!(actual_cooldown, expected_cooldown);
        prop_assert_eq!(actual_elapsed, expected_elapsed);
        Ok(())
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum KeySlot {
        SharedA,
        SharedB,
        Unshared,
    }

    #[derive(Clone, Debug)]
    struct ConcurrentActor {
        key: KeySlot,
        arrive_at_ms: u64,
        replayable: bool,
        attempts: Vec<ScriptedAttempt>,
    }

    fn concurrent_actor_strategy() -> impl Strategy<Value = ConcurrentActor> {
        let attempt = (
            prop_oneof![Just(0_u64), 100_u64..=2_500],
            (
                prop_oneof![Just(200_u16), Just(429_u16), Just(429_u16), Just(503_u16)],
                prop_oneof![
                    Just(ScriptedRetryAfter::None),
                    (0_u64..=15).prop_map(ScriptedRetryAfter::Seconds),
                    Just(ScriptedRetryAfter::Invalid),
                ],
            )
                .prop_map(|(status, retry_after)| ScriptedOutcome::Response {
                    status,
                    retry_after,
                }),
        )
            .prop_map(|(in_flight_ms, outcome)| ScriptedAttempt {
                in_flight_ms,
                outcome,
            });

        (
            prop_oneof![
                Just(KeySlot::SharedA),
                Just(KeySlot::SharedB),
                Just(KeySlot::Unshared),
            ],
            0_u64..=15_000,
            any::<bool>(),
            proptest::collection::vec(attempt, 3..=3),
        )
            .prop_map(
                |(key, arrive_at_ms, replayable, attempts)| ConcurrentActor {
                    key,
                    arrive_at_ms,
                    replayable,
                    attempts,
                },
            )
    }

    #[derive(Clone, Debug)]
    struct RecordedSend {
        actor_idx: usize,
        key: KeySlot,
        sent_at_ms: u64,
        completed_at_ms: u64,
        status: u16,
    }

    #[derive(Clone, Debug)]
    struct RecordedPublish {
        key: KeySlot,
        published_at_ms: u64,
        until_ms: u64,
    }

    fn check_concurrent_history(actors: &[ConcurrentActor]) -> Result<(), TestCaseError> {
        let (sends, publishes, outcomes, final_a, final_b, snapshots_a, snapshots_b) =
            run_paused(async {
                let start = Instant::now();
                let key_a = RateLimit::default();
                let key_b = RateLimit::default();
                let sends = Arc::new(StdMutex::new(Vec::<RecordedSend>::new()));
                let publishes = Arc::new(StdMutex::new(Vec::<RecordedPublish>::new()));
                let snapshots_a = Arc::new(StdMutex::new(Vec::<u64>::new()));
                let snapshots_b = Arc::new(StdMutex::new(Vec::<u64>::new()));

                let mut handles = Vec::with_capacity(actors.len());
                for (actor_idx, actor) in actors.iter().cloned().enumerate() {
                    let limit = match actor.key {
                        KeySlot::SharedA => Some(key_a.clone()),
                        KeySlot::SharedB => Some(key_b.clone()),
                        KeySlot::Unshared => None,
                    };
                    let sends = sends.clone();
                    let publishes = publishes.clone();
                    let snapshots = match actor.key {
                        KeySlot::SharedA => Some(snapshots_a.clone()),
                        KeySlot::SharedB => Some(snapshots_b.clone()),
                        KeySlot::Unshared => None,
                    };

                    handles.push(tokio::spawn(async move {
                        if actor.arrive_at_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(actor.arrive_at_ms)).await;
                        }
                        let mut queue: VecDeque<ScriptedAttempt> = actor.attempts.into();
                        let mut attempt_idx = 0u32;
                        let key = actor.key;
                        let replayable = actor.replayable;
                        let limit_for_snapshot = limit.clone();

                        let result = execute_with_retry::<SyntheticError, _>(
                            RetryStrategy::Timeout,
                            limit,
                            || {
                                let attempt = queue
                                    .pop_front()
                                    .expect("retry loop must not exceed scripted attempts");
                                let current_attempt = attempt_idx;
                                attempt_idx += 1;
                                let sent_at_ms = start.elapsed().as_millis() as u64;
                                let sends = sends.clone();
                                let publishes = publishes.clone();
                                let snapshots = snapshots.clone();
                                let limit_for_snapshot = limit_for_snapshot.clone();

                                Some((replayable, async move {
                                    if attempt.in_flight_ms > 0 {
                                        tokio::time::sleep(Duration::from_millis(
                                            attempt.in_flight_ms,
                                        ))
                                        .await;
                                    }
                                    let ScriptedOutcome::Response {
                                        status,
                                        retry_after,
                                    } = attempt.outcome
                                    else {
                                        unreachable!("concurrent generator emits responses only");
                                    };
                                    let completed_at_ms = start.elapsed().as_millis() as u64;
                                    sends.lock().unwrap().push(RecordedSend {
                                        actor_idx,
                                        key,
                                        sent_at_ms,
                                        completed_at_ms,
                                        status,
                                    });
                                    if key != KeySlot::Unshared && status == 429 {
                                        let delay_ms =
                                            retry_after.oracle_delay_ms(completed_at_ms).unwrap_or(
                                                EXPECTED_BACKOFF_MS[current_attempt as usize],
                                            );
                                        publishes.lock().unwrap().push(RecordedPublish {
                                            key,
                                            published_at_ms: completed_at_ms,
                                            until_ms: completed_at_ms + delay_ms,
                                        });
                                    }
                                    if let (Some(limit), Some(snaps)) =
                                        (&limit_for_snapshot, &snapshots)
                                    {
                                        let guard = limit.0.lock().await;
                                        if let Some(until) = *guard {
                                            snaps.lock().unwrap().push(
                                                until.duration_since(start).as_millis() as u64,
                                            );
                                        }
                                    }
                                    let header = retry_after.header_bytes();
                                    Ok(synthetic_response(
                                        StatusCode::from_u16(status).unwrap(),
                                        header.as_deref(),
                                        "body",
                                    ))
                                }))
                            },
                            synthetic_should_retry,
                            || fixed_epoch() + start.elapsed(),
                        )
                        .await;

                        let outcome = match result {
                            Ok(resp) => ExpectedResult::Response(resp.status().as_u16()),
                            Err(RetryFailure::Immediate(err)) => ExpectedResult::Immediate(err),
                            Err(RetryFailure::TooManyFailures(err)) => {
                                ExpectedResult::TooManyFailures(err)
                            }
                            Err(RetryFailure::RateLimitWaitExceeded) => {
                                ExpectedResult::RateLimitWaitExceeded
                            }
                        };
                        (actor_idx, outcome)
                    }));
                }

                let mut outcomes = vec![None; actors.len()];
                for handle in handles {
                    let (idx, outcome) = handle.await.unwrap();
                    outcomes[idx] = Some(outcome);
                }

                let final_a = (*key_a.0.lock().await)
                    .map(|instant| instant.duration_since(start).as_millis() as u64);
                let final_b = (*key_b.0.lock().await)
                    .map(|instant| instant.duration_since(start).as_millis() as u64);

                (
                    sends.lock().unwrap().clone(),
                    publishes.lock().unwrap().clone(),
                    outcomes.into_iter().map(Option::unwrap).collect::<Vec<_>>(),
                    final_a,
                    final_b,
                    snapshots_a.lock().unwrap().clone(),
                    snapshots_b.lock().unwrap().clone(),
                )
            });

        // 1. Observed cooldown values on each shared key are monotonic.
        for snaps in [&snapshots_a, &snapshots_b] {
            for pair in snaps.windows(2) {
                prop_assert!(
                    pair[0] <= pair[1],
                    "shared cooldown shrank from {}ms to {}ms",
                    pair[0],
                    pair[1]
                );
            }
        }

        // 2. Final shared key state equals max of published 429 cooldowns on that key
        //    (and None when no 429 occurred on that key).
        for (key, final_until) in [(KeySlot::SharedA, final_a), (KeySlot::SharedB, final_b)] {
            let expected_final = publishes
                .iter()
                .filter(|p| p.key == key)
                .map(|p| p.until_ms)
                .max();
            prop_assert_eq!(final_until, expected_final, "key={:?}", key);
        }

        // 3. Per-actor attempt bounds, deadline bounds, and key isolation.
        let budget_ms = MAX_RETRY_ELAPSED.as_millis() as u64;
        for (idx, actor) in actors.iter().enumerate() {
            let actor_sends: Vec<&RecordedSend> =
                sends.iter().filter(|s| s.actor_idx == idx).collect();
            let max_sends = if actor.replayable {
                RETRY_MAX as usize
            } else {
                1
            };
            prop_assert!(
                actor_sends.len() <= max_sends,
                "actor {idx} sent {} times (max {max_sends})",
                actor_sends.len()
            );

            if actor_sends.is_empty() {
                prop_assert_eq!(outcomes[idx], ExpectedResult::RateLimitWaitExceeded);
            } else {
                prop_assert_ne!(outcomes[idx], ExpectedResult::RateLimitWaitExceeded);
            }

            let deadline_ms = actor.arrive_at_ms + budget_ms;
            if actor.key != KeySlot::Unshared {
                for (attempt_pos, send) in actor_sends.iter().enumerate() {
                    if attempt_pos == 0 {
                        prop_assert!(
                            send.sent_at_ms < deadline_ms,
                            "actor {idx} first send at {}ms >= deadline {}ms",
                            send.sent_at_ms,
                            deadline_ms
                        );
                    } else if send.sent_at_ms >= deadline_ms {
                        // In-flight HTTP sends are not bounded by MAX_RETRY_ELAPSED. If one
                        // completes with 429 and an already-expired cooldown (e.g. Retry-After: 0)
                        // at or past the deadline, Cooldown::wait returns immediately without
                        // sleeping. Any wait itself must still stay strictly before the deadline.
                        let prev = actor_sends[attempt_pos - 1];
                        prop_assert!(
                            prev.status == 429
                                && prev.completed_at_ms >= deadline_ms
                                && send.sent_at_ms == prev.completed_at_ms,
                            "actor {idx} attempt {attempt_pos} waited until {}ms >= deadline {}ms \
                             (prev status={}, completed_at={}ms)",
                            send.sent_at_ms,
                            deadline_ms,
                            prev.status,
                            prev.completed_at_ms
                        );
                    }
                }
            }

            // Unshared requests and keys with zero 429s never experience cooldown wait.
            let key_saw_429 = actor.key != KeySlot::Unshared
                && sends.iter().any(|s| s.key == actor.key && s.status == 429);
            if actor.key == KeySlot::Unshared || !key_saw_429 {
                prop_assert!(!actor_sends.is_empty());
                prop_assert_eq!(
                    actor_sends[0].sent_at_ms,
                    actor.arrive_at_ms,
                    "actor {} on {:?} should not wait on unrelated key cooldowns",
                    idx,
                    actor.key
                );
            }
        }

        // 4. No send on a shared key starts while a strictly earlier published cooldown
        //    on that same key is still active.
        for send in sends.iter().filter(|s| s.key != KeySlot::Unshared) {
            for pub_event in publishes.iter().filter(|p| p.key == send.key) {
                if pub_event.published_at_ms < send.sent_at_ms {
                    prop_assert!(
                        send.sent_at_ms >= pub_event.until_ms,
                        "send at {}ms violated earlier cooldown until {}ms (published at {}ms) on \
                         {:?}",
                        send.sent_at_ms,
                        pub_event.until_ms,
                        pub_event.published_at_ms,
                        send.key
                    );
                }
            }
        }

        Ok(())
    }

    #[test]
    fn shared_zero_retry_after_after_in_flight_deadline_obeys_concurrent_invariants() {
        let actors = vec![
            ConcurrentActor {
                key: KeySlot::SharedA,
                arrive_at_ms: 0,
                replayable: true,
                attempts: vec![
                    ScriptedAttempt {
                        in_flight_ms: 0,
                        outcome: ScriptedOutcome::Response {
                            status: 429,
                            retry_after: ScriptedRetryAfter::Seconds(10),
                        },
                    },
                    ScriptedAttempt {
                        in_flight_ms: 0,
                        outcome: ScriptedOutcome::Response {
                            status: 429,
                            retry_after: ScriptedRetryAfter::Seconds(10),
                        },
                    },
                    ScriptedAttempt {
                        in_flight_ms: 0,
                        outcome: ScriptedOutcome::Response {
                            status: 200,
                            retry_after: ScriptedRetryAfter::None,
                        },
                    },
                ],
            },
            ConcurrentActor {
                key: KeySlot::SharedA,
                arrive_at_ms: 1,
                replayable: true,
                attempts: vec![
                    ScriptedAttempt {
                        in_flight_ms: 1_000,
                        outcome: ScriptedOutcome::Response {
                            status: 429,
                            retry_after: ScriptedRetryAfter::Seconds(0),
                        },
                    },
                    ScriptedAttempt {
                        in_flight_ms: 0,
                        outcome: ScriptedOutcome::Response {
                            status: 200,
                            retry_after: ScriptedRetryAfter::None,
                        },
                    },
                    ScriptedAttempt {
                        in_flight_ms: 0,
                        outcome: ScriptedOutcome::Response {
                            status: 200,
                            retry_after: ScriptedRetryAfter::None,
                        },
                    },
                ],
            },
        ];

        check_concurrent_history(&actors).unwrap();
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(DEFAULT_RETRY_AFTER_CASES))]

        #[test]
        fn retry_after_header_parsing_obeys_bounds(case in retry_after_case_strategy()) {
            let now = fixed_epoch();
            let max_sleep = Duration::from_secs(MAX_SLEEP_TIME_SECS);
            let (header_bytes, expected) = match case {
                RetryAfterCase::Missing => (None, None),
                RetryAfterCase::Integer(secs) => (
                    Some(secs.to_string().into_bytes()),
                    Some(Duration::from_secs(secs.min(MAX_SLEEP_TIME_SECS))),
                ),
                RetryAfterCase::Rfc2822 {
                    delta_secs,
                    tz_offset_secs,
                } => {
                    let formatted = format_rfc2822_offset(now, delta_secs, tz_offset_secs);
                    let expected = if delta_secs < 0 {
                        None
                    } else {
                        Some(Duration::from_secs((delta_secs as u64).min(MAX_SLEEP_TIME_SECS)))
                    };
                    (Some(formatted.into_bytes()), expected)
                }
                RetryAfterCase::Invalid(raw) => (Some(raw.into_bytes()), None),
            };

            let response = synthetic_response(
                StatusCode::TOO_MANY_REQUESTS,
                header_bytes.as_deref(),
                "",
            );
            let parsed = retry_after(&response, now);
            if let Some(duration) = parsed {
                prop_assert!(duration <= max_sleep);
            }
            prop_assert_eq!(parsed, expected);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(DEFAULT_RETRY_LOOP_CASES))]

        #[test]
        fn retry_loop_respects_budget_bounds_and_attempt_limits(
            case in single_request_case_strategy(),
        ) {
            check_single_request_case(&case)?;
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(DEFAULT_CONCURRENT_CASES))]

        #[test]
        fn shared_and_independent_keys_coordinate_monotonically(
            actors in proptest::collection::vec(concurrent_actor_strategy(), 2..=6),
        ) {
            check_concurrent_history(&actors)?;
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(EXTENDED_RETRY_LOOP_CASES))]

        #[test]
        #[ignore = "extended generated exploration; run with --ignored"]
        fn extended_retry_loop_respects_budget_bounds_and_attempt_limits(
            case in single_request_case_strategy(),
        ) {
            check_single_request_case(&case)?;
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(EXTENDED_CONCURRENT_CASES))]

        #[test]
        #[ignore = "extended generated exploration; run with --ignored"]
        fn extended_shared_and_independent_keys_coordinate_monotonically(
            actors in proptest::collection::vec(concurrent_actor_strategy(), 2..=8),
        ) {
            check_concurrent_history(&actors)?;
        }
    }
}
