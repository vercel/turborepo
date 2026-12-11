use std::fs;

use super::*;

#[tokio::test]
async fn rechecks_cached_bytes_and_repairs_corruption() -> TestResult {
    let server = Fixture::sequence(&[OK]).await?;
    let dir = tempfile::tempdir()?;
    let client = server.client()?.with_cache_dir(dir.path().to_owned());
    let pin = ExpectedSha256::from_hex(ABC_SHA256)?;
    let url = server.url();
    let first = client.download_verified(&url, pin, limits(3)?).await?;
    assert_eq!(first.downloaded_bytes(), 3);
    let path = dir.path().join(format!("sha256-{ABC_SHA256}"));
    assert_eq!(fs::read(&path)?, b"abc");
    for bad in [b"bad".as_slice(), b"oversized"] {
        fs::write(&path, bad)?;
        let repaired = client.download_verified(&url, pin, limits(3)?).await?;
        assert_eq!(repaired.as_bytes(), b"abc");
        assert_eq!(fs::read(&path)?, b"abc");
    }
    let restored = tempfile::tempdir()?;
    fs::copy(&path, restored.path().join(format!("sha256-{ABC_SHA256}")))?;
    let client = server.client()?.with_cache_dir(restored.path().to_owned());
    let other_url = format!("{}/another-path", server.origin);
    let hit = client
        .download_verified(&other_url, pin, limits(3)?)
        .await?;
    assert_eq!(hit.downloaded_bytes(), 0);
    assert_eq!(hit.as_bytes(), b"abc");
    assert_eq!(server.hits(), 3);
    assert!(matches!(
        client
            .download_verified("https://other.test/file", pin, limits(3)?)
            .await,
        Err(Error::UnapprovedOrigin)
    ));
    assert!(matches!(
        client.download_verified(&url, pin, limits(2)?).await,
        Err(Error::TooLarge)
    ));
    Ok(())
}

#[tokio::test]
async fn sha512_hits_still_require_the_additional_sha256_pin() -> TestResult {
    let server = Fixture::sequence(&[OK]).await?;
    let dir = tempfile::tempdir()?;
    let client = server.client()?.with_cache_dir(dir.path().to_owned());
    let digest = ExpectedSha512::from_hex(&hex::encode(Sha512::digest(b"abc")))?;
    let url = server.url();
    client
        .download_verified_sha512(&url, digest, None, limits(3)?)
        .await?;
    let good = ExpectedSha256::from_hex(ABC_SHA256)?;
    let hit = client
        .download_verified_sha512(&url, digest, Some(good), limits(3)?)
        .await?;
    assert_eq!(hit.downloaded_bytes(), 0);
    assert_eq!(server.hits(), 1);
    let bad = ExpectedSha256::from_hex(&"0".repeat(64))?;
    assert!(matches!(
        client
            .download_verified_sha512(&url, digest, Some(bad), limits(3)?)
            .await,
        Err(Error::DigestMismatch)
    ));
    assert_eq!(server.hits(), 2);
    Ok(())
}

#[tokio::test]
async fn only_verified_downloads_populate_the_cache() -> TestResult {
    let server = Fixture::sequence(&[OK]).await?;
    let dir = tempfile::tempdir()?;
    let client = server.client()?.with_cache_dir(dir.path().to_owned());
    let url = server.url();
    client.read_metadata(&url, limits(3)?).await?;
    client.download_unpinned(&url, limits(3)?).await?;
    let bad = ExpectedSha256::from_hex(&"0".repeat(64))?;
    assert!(matches!(
        client.download_verified(&url, bad, limits(3)?).await,
        Err(Error::DigestMismatch)
    ));
    assert_eq!(fs::read_dir(dir.path())?.count(), 0);
    let file = dir.path().join("not-a-directory");
    fs::write(&file, b"unrelated")?;
    let bytes = client
        .with_cache_dir(file.clone())
        .download_verified(&url, ExpectedSha256::from_hex(ABC_SHA256)?, limits(3)?)
        .await?;
    assert_eq!(bytes.as_bytes(), b"abc");
    assert_eq!(fs::read(file)?, b"unrelated");
    Ok(())
}

#[tokio::test]
async fn concurrent_downloads_leave_one_usable_entry() -> TestResult {
    let server = Fixture::sequence(&[OK]).await?;
    let dir = tempfile::tempdir()?;
    let client = server.client()?.with_cache_dir(dir.path().to_owned());
    let pin = ExpectedSha256::from_hex(ABC_SHA256)?;
    let url = server.url();
    let limits = limits(3)?;
    let fetch = || client.download_verified(&url, pin, limits);
    let (one, two) = tokio::try_join!(fetch(), fetch())?;
    assert_eq!(one.as_bytes(), two.as_bytes());
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    drop(server);
    assert_eq!(fetch().await?.as_bytes(), b"abc");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn does_not_follow_restored_links() -> TestResult {
    let server = Fixture::sequence(&[OK]).await?;
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("target");
    fs::write(&target, b"abc")?;
    let entry = dir.path().join(format!("sha256-{ABC_SHA256}"));
    std::os::unix::fs::symlink(&target, &entry)?;
    let client = server.client()?.with_cache_dir(dir.path().to_owned());
    client
        .download_verified(
            &server.url(),
            ExpectedSha256::from_hex(ABC_SHA256)?,
            limits(3)?,
        )
        .await?;
    assert_eq!(server.hits(), 1);
    assert!(!entry.is_symlink());
    assert_eq!(fs::read(target)?, b"abc");
    Ok(())
}
