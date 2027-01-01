use super::*;

const ABC_SHA512: &str = concat!(
    "ddaf35a193617abacc417349ae20413112",
    "e6fa4e89a97ea20a9eeee64b55d39a219",
    "2992a274fc1a836ba3c23a3feebbd454d",
    "4423643ce80e2a9ac94fa54ca49f"
);

fn digest() -> Result<ExpectedSha512, Error> {
    ExpectedSha512::from_hex(ABC_SHA512)
}

#[test]
fn mandatory_hex_and_verified_identity() -> TestResult {
    assert!(matches!(
        ExpectedSha512::from_hex(""),
        Err(Error::MissingSha512Digest)
    ));
    for bad in [
        "abc".into(),
        "0".repeat(127),
        "0".repeat(129),
        "g".repeat(128),
        "é".repeat(64),
        format!("sha512.{ABC_SHA512}"),
    ] {
        assert!(matches!(
            ExpectedSha512::from_hex(&bad),
            Err(Error::InvalidSha512Digest)
        ));
    }
    for sha256 in [None, Some(ExpectedSha256::from_hex(ABC_SHA256)?)] {
        let artifact = VerifiedArtifact::verify_bytes_sha512(
            b"abc".to_vec(),
            ExpectedSha512::from_hex(&ABC_SHA512.to_uppercase())?,
            sha256,
        )?;
        assert_eq!(artifact.sha256_hex(), ABC_SHA256);
        assert_eq!(artifact.as_bytes(), b"abc");
        assert_eq!(artifact.into_bytes(), b"abc");
    }
    let empty = hex::encode(Sha512::digest([]));
    let artifact =
        VerifiedArtifact::verify_bytes_sha512(Vec::new(), ExpectedSha512::from_hex(&empty)?, None)?;
    assert!(artifact.as_bytes().is_empty());
    Ok(())
}

#[test]
fn mismatch_releases_no_bytes_and_sha512_precedes_additional_sha256() -> TestResult {
    let bad512 = ExpectedSha512::from_hex(&"0".repeat(128))?;
    let bad256 = ExpectedSha256::from_hex(&"0".repeat(64))?;
    for (sha512, sha256, expected) in [
        (bad512, None, Error::Sha512DigestMismatch),
        (bad512, Some(bad256), Error::Sha512DigestMismatch),
        (digest()?, Some(bad256), Error::DigestMismatch),
    ] {
        let error = VerifiedArtifact::verify_bytes_sha512(b"abc".to_vec(), sha512, sha256)
            .err()
            .ok_or("mismatch required")?;
        assert_eq!(error, expected);
        let diagnostic = format!("{error} {error:?}");
        assert!(!diagnostic.contains(ABC_SHA512));
        assert!(!diagnostic.contains(ABC_SHA256));
        assert_redacted(&error);
    }
    assert!(matches!(
        VerifiedArtifact::verify_bytes_sha512(b"abd".to_vec(), digest()?, None),
        Err(Error::Sha512DigestMismatch)
    ));
    Ok(())
}

#[tokio::test]
async fn bounded_download_reuses_verified_artifact_and_checks_both_pins() -> TestResult {
    let fixture = Fixture::new(OK, "", Duration::ZERO).await?;
    let client = fixture.client()?;
    for sha256 in [None, Some(ExpectedSha256::from_hex(ABC_SHA256)?)] {
        let artifact = client
            .download_verified_sha512(&fixture.url(), digest()?, sha256, limits(3)?)
            .await?;
        assert_eq!(artifact.sha256_hex(), ABC_SHA256);
        assert_eq!(artifact.as_bytes(), b"abc");
    }
    let bad512 = ExpectedSha512::from_hex(&"0".repeat(128))?;
    let bad256 = ExpectedSha256::from_hex(&"0".repeat(64))?;
    for (sha512, sha256, expected) in [
        (bad512, Some(bad256), Error::Sha512DigestMismatch),
        (digest()?, Some(bad256), Error::DigestMismatch),
    ] {
        let error = client
            .download_verified_sha512(&fixture.url(), sha512, sha256, limits(3)?)
            .await
            .err()
            .ok_or("mismatch required")?;
        assert_eq!(error, expected);
        assert_redacted(&error);
    }
    assert!(matches!(
        client
            .download_verified_sha512(&fixture.url(), digest()?, None, limits(2)?)
            .await,
        Err(Error::TooLarge)
    ));

    // Multi-chunk streaming updates both SHA-512 and optional SHA-256 across
    // chunks.
    let chunked = Fixture::parts(&[
        (
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            Duration::ZERO,
        ),
        ("1\r\na\r\n", Duration::ZERO),
        ("2\r\nbc\r\n", Duration::ZERO),
        ("0\r\n\r\n", Duration::ZERO),
    ])
    .await?;
    let artifact = chunked
        .client()?
        .download_verified_sha512(
            &chunked.url(),
            digest()?,
            Some(ExpectedSha256::from_hex(ABC_SHA256)?),
            limits(3)?,
        )
        .await?;
    assert_eq!(artifact.as_bytes(), b"abc");

    // Origin, credential, and redirect policies apply identically to SHA-512
    // fetches.
    let denied = loopback_client(http_fixture_builder(), &[])?;
    assert!(matches!(
        denied
            .download_verified_sha512(&fixture.url(), digest()?, None, limits(3)?)
            .await,
        Err(Error::UnapprovedOrigin)
    ));
    let credentials = fixture
        .url()
        .replacen("://", "://user:private-password@", 1);
    assert!(matches!(
        client
            .download_verified_sha512(&credentials, digest()?, None, limits(3)?)
            .await,
        Err(Error::UrlCredentials)
    ));
    let hits_before_redirect = fixture.hits();
    let source = Fixture::new(&redirect_response(302, &fixture.url()), "", Duration::ZERO).await?;
    let redirect_client = loopback_client(
        http_fixture_builder().redirect(Policy::limited(10)),
        &[&source.origin, &fixture.origin],
    )?;
    assert!(matches!(
        redirect_client
            .download_verified_sha512(&source.url(), digest()?, None, limits(3)?)
            .await,
        Err(Error::RedirectRejected)
    ));
    assert_eq!(fixture.hits(), hits_before_redirect);
    Ok(())
}
