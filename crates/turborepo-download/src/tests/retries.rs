use super::*;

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
    let source = Fixture::new(&redirect_response(302, &target.url()), "", Duration::ZERO).await?;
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
    assert_eq!((source.hits(), target.hits()), (2, 2));
    Ok(())
}

#[tokio::test]
async fn only_a_status_that_a_new_request_can_clear_is_retried() -> TestResult {
    for code in [408, 500, 502, 503, 504, 618] {
        assert!(transient(StatusCode::from_u16(code)?), "status {code}");
    }
    for code in [200, 302, 400, 403, 404, 407, 429] {
        assert!(!transient(StatusCode::from_u16(code)?), "status {code}");
    }
    let mut handles = Vec::new();
    for code in [408, 500, 502, 503, 504, 618] {
        handles.push(tokio::spawn(async move {
            let fixture = Fixture::sequence(&[&status(code), OK])
                .await
                .map_err(|e| e.to_string())?;
            let result = fixture
                .client()
                .map_err(|e| e.to_string())?
                .read_metadata(&fixture.url(), roomy(3).map_err(|e| e.to_string())?)
                .await;
            assert_eq!(result, Ok(b"abc".to_vec()), "status {code}");
            assert_eq!(fixture.hits(), 2, "status {code}");
            Ok::<_, String>(())
        }));
    }
    for handle in handles {
        handle.await??;
    }
    let final_statuses = [
        (400, Error::HttpStatus(400)),
        (403, Error::HttpStatus(403)),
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
    let limits = Limits::new(3, Duration::from_millis(100))?;
    let result = fixture
        .client()?
        .read_metadata(&fixture.url(), limits)
        .await;
    assert_eq!(result, Err(Error::HttpStatus(503)));
    assert_eq!(fixture.hits(), 1);
    Ok(())
}
