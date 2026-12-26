use anyhow::Result;
use turbopath::{AbsoluteSystemPath, AnchoredSystemPath, AnchoredSystemPathBuf};
use turborepo_analytics::AnalyticsEvent;
use turborepo_api_client::analytics;

pub(crate) struct TestFile {
    path: AnchoredSystemPathBuf,
    contents: Option<&'static str>,
}

impl TestFile {
    pub(crate) fn file(path: AnchoredSystemPathBuf, contents: &'static str) -> Self {
        Self {
            path,
            contents: Some(contents),
        }
    }

    pub(crate) fn directory(path: AnchoredSystemPathBuf) -> Self {
        Self {
            path,
            contents: None,
        }
    }

    pub(crate) fn create(&self, repo_root: &AbsoluteSystemPath) -> Result<()> {
        let file_path = repo_root.resolve(&self.path);
        match self.contents {
            Some(contents) => {
                std::fs::create_dir_all(file_path.parent().unwrap())?;
                std::fs::write(file_path, contents)?;
            }
            None => {
                std::fs::create_dir(&file_path)?;
            }
        }

        Ok(())
    }

    pub(crate) fn path(&self) -> &AnchoredSystemPath {
        &self.path
    }

    pub(crate) fn contents(&self) -> Option<&str> {
        self.contents
    }
}

pub(crate) struct TestCase {
    pub files: Vec<TestFile>,
    pub duration: u64,
    pub hash: &'static str,
}

impl TestCase {
    pub(crate) fn initialize(&self, repo_root: &AbsoluteSystemPath) -> Result<()> {
        for file in &self.files {
            file.create(repo_root)?;
        }

        Ok(())
    }
}

pub(crate) async fn validate_analytics(
    test_cases: &[TestCase],
    source: analytics::CacheSource,
    port: u16,
) -> Result<()> {
    let expected_count = test_cases.len() * 2;

    // Analytics events are sent via fire-and-forget tokio::spawn tasks, so they
    // may not have arrived at the mock server immediately after close(). Poll
    // with a short retry loop.
    let mut analytics_events: Vec<AnalyticsEvent> = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let response = reqwest::get(format!("http://localhost:{port}/v8/artifacts/events")).await?;
        assert_eq!(response.status(), 200);
        analytics_events = response.json().await?;
        if analytics_events.len() >= expected_count || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    assert_eq!(analytics_events.len(), expected_count);

    println!("{analytics_events:#?}");
    for test_case in test_cases {
        println!("finding {}", test_case.hash);
        // We should have a hit and a miss event for both test cases
        analytics_events
            .iter()
            .find(|event| {
                event.hash == test_case.hash
                    && matches!(event.event, analytics::CacheEvent::Miss)
                    && event.source == source
            })
            .unwrap();

        analytics_events
            .iter()
            .find(|event| {
                event.hash == test_case.hash
                    && matches!(event.event, analytics::CacheEvent::Hit)
                    && event.source == source
            })
            .unwrap();
    }

    Ok(())
}

pub(crate) fn get_test_cases() -> Vec<TestCase> {
    vec![
        TestCase {
            files: vec![TestFile::file(
                AnchoredSystemPathBuf::try_from("package.json").unwrap(),
                "hello world",
            )],
            duration: 58,
            hash: "Faces Places",
        },
        TestCase {
            files: vec![
                TestFile::file(
                    AnchoredSystemPathBuf::try_from("package.json").unwrap(),
                    "Days of Heaven",
                ),
                TestFile::file(
                    AnchoredSystemPathBuf::try_from("package-lock.json").unwrap(),
                    "Badlands",
                ),
            ],
            duration: 1284,
            hash: "Cleo from 5 to 7",
        },
        TestCase {
            files: vec![
                TestFile::file(
                    AnchoredSystemPathBuf::try_from("package.json").unwrap(),
                    "Days of Heaven",
                ),
                TestFile::file(
                    AnchoredSystemPathBuf::try_from("package-lock.json").unwrap(),
                    "Badlands",
                ),
                TestFile::directory(AnchoredSystemPathBuf::try_from("src").unwrap()),
                TestFile::file(
                    AnchoredSystemPathBuf::try_from("src/main.js").unwrap(),
                    "Tree of Life",
                ),
            ],
            duration: 12845,
            hash: "The Gleaners and I",
        },
    ]
}
