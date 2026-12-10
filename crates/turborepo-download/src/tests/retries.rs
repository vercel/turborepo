use super::{redirects::redirect, *};

fn status(code: u16) -> String {
    format!("HTTP/1.1 {code} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// A time limit that every pause between attempts fits in, also on a slow
/// machine.
fn roomy(bytes: usize) -> Result<Limits, Error> {
    Limits::new(bytes, Duration::from_secs(30))
}

#[tokio::test]
async fn an_expired_redirect_is_asked_for_again_at_the_first_url() -> TestResult {
    // What a GitHub release download does when `github.com` hands out a
    // redirect that its CDN no longer accepts, and then a fresh one.
    let target = Fixture::sequence(&[&status(618), OK]).await?;
    let source = Fixture::new(&redirect(302, &target.url()), "", Duration::ZERO).await?;
    let artifact = source
        .client()?
        .with_https_redirects()
        .download_verified(
            &source.url(),
            ExpectedSha256::from_hex(ABC_SHA256)?,
            roomy(3)?,
        )
        .await?;
    assert_eq!(artifact.as_bytes(), b"abc");
    // Asking the target again would only repeat the redirect that expired.
    assert_eq!((source.hits(), target.hits()), (2, 2));
    Ok(())
}

#[tokio::test]
async fn only_a_status_that_a_new_request_can_clear_is_retried() -> TestResult {
    for code in [408, 500, 502, 503, 504, 618] {
        let fixture = Fixture::sequence(&[&status(code), OK]).await?;
        let result = fixture
            .client()?
            .read_metadata(&fixture.url(), roomy(3)?)
            .await;
        assert_eq!(result, Ok(b"abc".to_vec()), "status {code}");
        assert_eq!(fixture.hits(), 2, "status {code}");
    }
    let final_statuses = [
        (400, Error::HttpStatus(400)),
        (403, Error::HttpStatus(403)),
        // `download_unpinned` callers read this one as "no such artifact".
        (404, Error::HttpStatus(404)),
        (407, Error::ProxyAuthenticationRequired),
        (429, Error::HttpStatus(429)),
    ];
    for (code, expected) in final_statuses {
        let fixture = Fixture::sequence(&[&status(code), OK]).await?;
        let result = fixture
            .client()?
            .read_metadata(&fixture.url(), roomy(3)?)
            .await;
        assert_eq!(result, Err(expected), "status {code}");
        assert_eq!(fixture.hits(), 1, "status {code}");
    }
    Ok(())
}

#[tokio::test]
async fn a_status_that_does_not_clear_is_reported_after_the_last_attempt() -> TestResult {
    let fixture = Fixture::sequence(&[&status(618)]).await?;
    let result = fixture
        .client()?
        .read_metadata(&fixture.url(), roomy(3)?)
        .await;
    assert_eq!(result, Err(Error::HttpStatus(618)));
    assert_eq!(fixture.hits(), 1 + RETRY_DELAYS.len());
    Ok(())
}

#[tokio::test]
async fn a_retry_that_cannot_start_inside_the_time_limit_is_not_made() -> TestResult {
    let fixture = Fixture::sequence(&[&status(503), OK]).await?;
    // Shorter than the first pause, so the retry would begin after the limit.
    let limits = Limits::new(3, Duration::from_millis(100))?;
    let result = fixture
        .client()?
        .read_metadata(&fixture.url(), limits)
        .await;
    // The status, and not a timeout: the status is why the download failed.
    assert_eq!(result, Err(Error::HttpStatus(503)));
    assert_eq!(fixture.hits(), 1);
    Ok(())
}

#[tokio::test]
async fn stalled_headers_and_stalled_bodies_retry_with_fresh_verification() -> TestResult {
    let header = "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n";
    // `Fixture::serve` handles one connection at a time, so keep the stall
    // longer than `idle_timeout` (80ms) but shorter than `RETRY_DELAYS[0]` (250ms).
    let stalled_headers = Fixture::serve(vec![
        vec![(OK.to_owned(), Duration::from_millis(160))],
        vec![(OK.to_owned(), Duration::ZERO)],
    ])
    .await?;
    let artifact = stalled_headers
        .client()?
        .with_idle_timeout(Duration::from_millis(80))
        .download_verified(
            &stalled_headers.url(),
            ExpectedSha256::from_hex(ABC_SHA256)?,
            roomy(3)?,
        )
        .await?;
    assert_eq!(artifact.as_bytes(), b"abc");
    assert_eq!(stalled_headers.hits(), 2);

    // Partial bytes fed into the first attempt must not corrupt the retry's digest.
    let stalled_body = Fixture::serve(vec![
        vec![
            (format!("{header}a"), Duration::ZERO),
            ("bc".to_owned(), Duration::from_millis(160)),
        ],
        vec![(OK.to_owned(), Duration::ZERO)],
    ])
    .await?;
    let artifact = stalled_body
        .client()?
        .with_idle_timeout(Duration::from_millis(80))
        .download_verified(
            &stalled_body.url(),
            ExpectedSha256::from_hex(ABC_SHA256)?,
            roomy(3)?,
        )
        .await?;
    assert_eq!(artifact.as_bytes(), b"abc");
    assert_eq!(stalled_body.hits(), 2);
    Ok(())
}

#[tokio::test]
async fn slow_progressing_stream_succeeds_without_hitting_idle_timeout() -> TestResult {
    let header = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let fixture = Fixture::parts(&[
        (header, Duration::ZERO),
        ("1\r\na\r\n", Duration::from_millis(40)),
        ("1\r\nb\r\n", Duration::from_millis(40)),
        ("1\r\nc\r\n", Duration::from_millis(40)),
        ("0\r\n\r\n", Duration::ZERO),
    ])
    .await?;
    let artifact = fixture
        .client()?
        .with_idle_timeout(Duration::from_millis(100))
        .download_verified(
            &fixture.url(),
            ExpectedSha256::from_hex(ABC_SHA256)?,
            roomy(3)?,
        )
        .await?;
    assert_eq!(artifact.as_bytes(), b"abc");
    assert_eq!(fixture.hits(), 1);
    Ok(())
}
