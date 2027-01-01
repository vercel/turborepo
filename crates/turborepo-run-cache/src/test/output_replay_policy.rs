use super::*;

const ALL_MODES: [OutputLogsMode; 5] = [
    OutputLogsMode::Full,
    OutputLogsMode::NewOnly,
    OutputLogsMode::HashOnly,
    OutputLogsMode::ErrorsOnly,
    OutputLogsMode::None,
];

fn cache_opts_with(
    repo_root: &AbsoluteSystemPathBuf,
    local: CacheActions,
    remote: CacheActions,
) -> CacheOpts {
    CacheOpts {
        cache_dir: repo_root.as_path().join(".turbo/cache"),
        cache: CacheConfig { local, remote },
        workers: 1,
        remote_cache_opts: None,
        cache_max_age: None,
        cache_max_size: None,
    }
}

fn build_run_cache(
    repo_root: &AbsoluteSystemPathBuf,
    run_cache_opts: RunCacheOpts,
    local: CacheActions,
    remote: CacheActions,
    output_watcher: Option<Arc<dyn OutputWatcher>>,
    ui: ColorConfig,
    is_dry_run: bool,
) -> Arc<RunCache> {
    let cache_opts = cache_opts_with(repo_root, local, remote);
    let cache = AsyncCache::new(&cache_opts, repo_root, None, None).unwrap();
    Arc::new(RunCache::new(
        cache,
        repo_root,
        run_cache_opts,
        &cache_opts,
        output_watcher,
        ui,
        is_dry_run,
        resolved_git_state(),
        RunEventSender::new(Arc::new(Logger::new(vec![]))),
    ))
}

fn recording_handle_for(
    task_name: &str,
) -> (Arc<RecordingSink>, turborepo_log::grouping::TaskHandle) {
    let sink = Arc::new(RecordingSink::default());
    let logger = Arc::new(Logger::new(vec![Box::new(sink.clone())]));
    let layer = GroupingLayer::new(logger, turborepo_log::grouping::GroupingMode::Passthrough);
    let handle = layer.task(task_name);
    (sink, handle)
}

fn expected_miss_or_bypass_status(
    verb: &str,
    hash: &str,
    mode: OutputLogsMode,
    errors_only_show_hash: bool,
) -> String {
    match mode {
        OutputLogsMode::Full | OutputLogsMode::NewOnly | OutputLogsMode::HashOnly => {
            format!("{verb} {hash}")
        }
        OutputLogsMode::ErrorsOnly if errors_only_show_hash => {
            format!("{verb} {hash} (only logging errors)")
        }
        OutputLogsMode::ErrorsOnly | OutputLogsMode::None => String::new(),
    }
}

fn expected_hit_status(
    more_context: &str,
    hash: &str,
    mode: OutputLogsMode,
    errors_only_show_hash: bool,
) -> (String, bool) {
    match mode {
        OutputLogsMode::Full => (
            format!("cache hit{more_context}, replaying logs {hash}"),
            true,
        ),
        OutputLogsMode::NewOnly | OutputLogsMode::HashOnly => (
            format!("cache hit{more_context}, suppressing logs {hash}"),
            false,
        ),
        OutputLogsMode::ErrorsOnly if errors_only_show_hash => (
            format!("cache hit{more_context}, replaying logs (no errors) {hash}"),
            false,
        ),
        OutputLogsMode::ErrorsOnly | OutputLogsMode::None => (String::new(), false),
    }
}

#[tokio::test]
async fn run_cache_resolves_output_logs_override_and_dry_run_precedence() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    let graph = javascript_graph(&repo_root, "packages").await;
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();

    let overrides = [
        None,
        Some(OutputLogsMode::Full),
        Some(OutputLogsMode::NewOnly),
        Some(OutputLogsMode::HashOnly),
        Some(OutputLogsMode::ErrorsOnly),
        Some(OutputLogsMode::None),
    ];

    for is_dry_run in [false, true] {
        for override_mode in overrides {
            let cache = build_run_cache(
                &repo_root,
                RunCacheOpts {
                    task_output_logs_override: override_mode,
                    errors_only_show_hash: false,
                },
                CacheActions::enabled(),
                CacheActions::disabled(),
                None,
                ColorConfig::new(true),
                is_dry_run,
            );
            for defined_mode in ALL_MODES {
                let definition = TaskDefinition {
                    output_logs: defined_mode,
                    ..Default::default()
                };
                let task = cache
                    .task_cache(TaskCacheContext {
                        task_definition: &definition,
                        package_context: &app_ctx,
                        task_id: TaskId::new("app", "build"),
                        hash: "precedence-hash",
                    })
                    .unwrap();
                let expected = if is_dry_run {
                    OutputLogsMode::None
                } else {
                    override_mode.unwrap_or(defined_mode)
                };
                assert_eq!(
                    task.output_logs(),
                    log_output_logs(expected),
                    "dry_run={is_dry_run}, override={override_mode:?}, defined={defined_mode:?}"
                );
            }
        }
    }

    let dry_run_cache = build_run_cache(
        &repo_root,
        RunCacheOpts {
            task_output_logs_override: Some(OutputLogsMode::Full),
            errors_only_show_hash: true,
        },
        CacheActions::enabled(),
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        true,
    );
    let definition = TaskDefinition {
        output_logs: OutputLogsMode::Full,
        ..Default::default()
    };
    let mut dry_task = dry_run_cache
        .task_cache(TaskCacheContext {
            task_definition: &definition,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "dry-run-suppress",
        })
        .unwrap();
    let mut terminal = Vec::new();
    {
        let mut writer = dry_task.output_writer(&mut terminal).unwrap();
        writer.write_all(b"suppressed-in-dry-run\n").unwrap();
        writer.flush().unwrap();
    }
    assert!(terminal.is_empty());
    let (sink, mut handle) = recording_handle_for("app#build");
    assert!(
        dry_task
            .restore_outputs(&mut handle)
            .await
            .unwrap()
            .is_none()
    );
    assert!(sink.output_string().is_empty());
}

#[tokio::test]
async fn cache_config_read_write_flags_control_reads_and_writes_independently() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    let graph = javascript_graph(&repo_root, "packages").await;
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();
    let definition = TaskDefinition {
        output_logs: OutputLogsMode::Full,
        ..Default::default()
    };

    let reader_writer = build_run_cache(
        &repo_root,
        RunCacheOpts::default(),
        CacheActions::enabled(),
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        false,
    );
    let mut warmer = reader_writer
        .task_cache(TaskCacheContext {
            task_definition: &definition,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "prewarmed-hash",
        })
        .unwrap();
    {
        let mut writer = warmer.output_writer(std::io::sink()).unwrap();
        writer.write_all(b"prewarmed-log\n").unwrap();
        writer.flush().unwrap();
    }
    warmer.save_outputs(Duration::from_millis(5)).await.unwrap();
    reader_writer.cache.wait().await.unwrap();

    for (index, (local_read, remote_read, local_write, remote_write)) in [false, true]
        .into_iter()
        .flat_map(|lr| {
            [false, true].into_iter().flat_map(move |rr| {
                [false, true]
                    .into_iter()
                    .flat_map(move |lw| [false, true].into_iter().map(move |rw| (lr, rr, lw, rw)))
            })
        })
        .enumerate()
    {
        let cache = build_run_cache(
            &repo_root,
            RunCacheOpts::default(),
            CacheActions {
                read: local_read,
                write: local_write,
            },
            CacheActions {
                read: remote_read,
                write: remote_write,
            },
            None,
            ColorConfig::new(true),
            false,
        );

        let mut prewarmed = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &app_ctx,
                task_id: TaskId::new("app", "build"),
                hash: "prewarmed-hash",
            })
            .unwrap();
        let _ = prewarmed.log_file_path.remove_file();

        assert_eq!(
            prewarmed.exists().await.unwrap().is_some(),
            local_read,
            "exists lr={local_read} rr={remote_read}"
        );
        let (sink, mut handle) = recording_handle_for("app#build");
        let restored = prewarmed.restore_outputs(&mut handle).await.unwrap();
        assert_eq!(
            restored.is_some(),
            local_read,
            "restore lr={local_read} rr={remote_read}"
        );
        let expected_prefix = if !local_read && !remote_read {
            "cache bypass, force executing prewarmed-hash\n"
        } else if local_read {
            "cache hit, replaying logs prewarmed-hash\nprewarmed-log\n"
        } else {
            "cache miss, executing prewarmed-hash\n"
        };
        assert_eq!(
            sink.output_string(),
            expected_prefix,
            "read flags lr={local_read} rr={remote_read}"
        );

        let write_hash = format!("write-check-{index}");
        let mut fresh = cache
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &app_ctx,
                task_id: TaskId::new("app", "build"),
                hash: &write_hash,
            })
            .unwrap();
        let _ = fresh.log_file_path.remove_file();
        let mut terminal = Vec::new();
        {
            let mut writer = fresh.output_writer(&mut terminal).unwrap();
            writer.write_all(b"fresh-log\n").unwrap();
            writer.flush().unwrap();
        }
        assert_eq!(terminal, b"fresh-log\n");
        let writes_enabled = local_write || remote_write;
        assert_eq!(
            fresh.log_file_path.exists(),
            writes_enabled,
            "log file lw={local_write} rw={remote_write}"
        );

        fresh.save_outputs(Duration::from_millis(5)).await.unwrap();
        cache.cache.wait().await.unwrap();

        let probe = reader_writer
            .task_cache(TaskCacheContext {
                task_definition: &definition,
                package_context: &app_ctx,
                task_id: TaskId::new("app", "build"),
                hash: &write_hash,
            })
            .unwrap();
        assert_eq!(
            probe.exists().await.unwrap().is_some(),
            local_write,
            "local cache entry lw={local_write} rw={remote_write}"
        );
        assert_eq!(
            !fresh.expanded_outputs().is_empty(),
            writes_enabled,
            "expanded_outputs lw={local_write} rw={remote_write}"
        );
    }
}

#[tokio::test]
async fn output_writer_and_save_outputs_enforce_log_mode_and_write_enablement_matrix() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    let graph = javascript_graph(&repo_root, "packages").await;
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();
    let probe_cache = build_run_cache(
        &repo_root,
        RunCacheOpts::default(),
        CacheActions::enabled(),
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        false,
    );

    let mut case_index = 0usize;
    for mode in ALL_MODES {
        for task_cache_enabled in [false, true] {
            for writes_enabled in [false, true] {
                case_index += 1;
                let hash = format!("writer-matrix-{case_index}");
                let cache = build_run_cache(
                    &repo_root,
                    RunCacheOpts::default(),
                    CacheActions {
                        read: true,
                        write: writes_enabled,
                    },
                    CacheActions::disabled(),
                    None,
                    ColorConfig::new(true),
                    false,
                );
                let definition = TaskDefinition {
                    cache: task_cache_enabled,
                    output_logs: mode,
                    outputs: TaskOutputs {
                        inclusions: vec!["dist/**".to_string()],
                        exclusions: Vec::new(),
                    },
                    ..Default::default()
                };
                let mut task = cache
                    .task_cache(TaskCacheContext {
                        task_definition: &definition,
                        package_context: &app_ctx,
                        task_id: TaskId::new("app", "build"),
                        hash: &hash,
                    })
                    .unwrap();
                let _ = task.log_file_path.remove_file();
                assert_eq!(task.is_caching_disabled(), !task_cache_enabled);

                let payload = format!("live-line-1-{case_index}\nlive-line-2\n");
                let mut terminal = Vec::new();
                {
                    let mut writer = task.output_writer(&mut terminal).unwrap();
                    writer.write_all(payload.as_bytes()).unwrap();
                    writer.flush().unwrap();
                }

                let forwards_live = matches!(mode, OutputLogsMode::Full | OutputLogsMode::NewOnly);
                let can_save = task_cache_enabled && writes_enabled;
                let creates_log_file = can_save || mode == OutputLogsMode::ErrorsOnly;

                assert_eq!(
                    String::from_utf8(terminal).unwrap(),
                    if forwards_live { payload.as_str() } else { "" },
                    "terminal bytes mode={mode:?} cache={task_cache_enabled} \
                     writes={writes_enabled}"
                );
                assert_eq!(
                    task.log_file_path.exists(),
                    creates_log_file,
                    "log file existence mode={mode:?} cache={task_cache_enabled} \
                     writes={writes_enabled}"
                );
                if creates_log_file {
                    assert_eq!(
                        task.log_file_path.read_to_string().unwrap(),
                        payload,
                        "log file bytes mode={mode:?} cache={task_cache_enabled} \
                         writes={writes_enabled}"
                    );
                }

                task.save_outputs(Duration::from_millis(5)).await.unwrap();
                cache.cache.wait().await.unwrap();

                let probe_def = TaskDefinition::default();
                let probe = probe_cache
                    .task_cache(TaskCacheContext {
                        task_definition: &probe_def,
                        package_context: &app_ctx,
                        task_id: TaskId::new("app", "build"),
                        hash: &hash,
                    })
                    .unwrap();
                assert_eq!(
                    probe.exists().await.unwrap().is_some(),
                    can_save,
                    "cache persisted mode={mode:?} cache={task_cache_enabled} \
                     writes={writes_enabled}"
                );
                assert_eq!(
                    task.expanded_outputs()
                        .contains(&task.log_spec.disk_path().to_owned()),
                    can_save,
                    "expanded outputs mode={mode:?} cache={task_cache_enabled} \
                     writes={writes_enabled}"
                );
                assert_eq!(
                    !cache.warnings.lock().unwrap().is_empty(),
                    can_save,
                    "missing-output warning only fires when writes are enabled: mode={mode:?} \
                     cache={task_cache_enabled} writes={writes_enabled}"
                );
            }
        }
    }
}

#[tokio::test]
async fn restore_outputs_and_exists_enforce_miss_bypass_and_hit_replay_matrix() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    let graph = javascript_graph(&repo_root, "packages").await;
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();

    let warmer_cache = build_run_cache(
        &repo_root,
        RunCacheOpts::default(),
        CacheActions::enabled(),
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        false,
    );
    let warm_def = TaskDefinition {
        output_logs: OutputLogsMode::Full,
        ..Default::default()
    };
    let mut warmer = warmer_cache
        .task_cache(TaskCacheContext {
            task_definition: &warm_def,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "hit-hash",
        })
        .unwrap();
    {
        let mut writer = warmer.output_writer(std::io::sink()).unwrap();
        writer.write_all(b"cached-line-1\ncached-line-2\n").unwrap();
        writer.flush().unwrap();
    }
    warmer.save_outputs(Duration::from_millis(5)).await.unwrap();
    warmer_cache.cache.wait().await.unwrap();
    let log_file_path = warmer.log_file_path.clone();

    let dist_file = repo_root.join_components(&["packages", "app", "dist", "only.txt"]);
    dist_file.ensure_dir().unwrap();
    dist_file.create_with_contents("artifact-only").unwrap();
    let no_log_def = TaskDefinition {
        output_logs: OutputLogsMode::Full,
        outputs: TaskOutputs {
            inclusions: vec!["dist/**".to_string()],
            exclusions: Vec::new(),
        },
        ..Default::default()
    };
    let mut no_log_warmer = warmer_cache
        .task_cache(TaskCacheContext {
            task_definition: &no_log_def,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "no-log-hash",
        })
        .unwrap();
    let _ = no_log_warmer.log_file_path.remove_file();
    no_log_warmer
        .save_outputs(Duration::from_millis(5))
        .await
        .unwrap();
    warmer_cache.cache.wait().await.unwrap();
    dist_file.remove_file().unwrap();

    for mode in ALL_MODES {
        for errors_only_show_hash in [false, true] {
            let run_opts = RunCacheOpts {
                task_output_logs_override: None,
                errors_only_show_hash,
            };

            let read_write_cache = build_run_cache(
                &repo_root,
                run_opts,
                CacheActions::enabled(),
                CacheActions::disabled(),
                None,
                ColorConfig::new(true),
                false,
            );
            let miss_def = TaskDefinition {
                output_logs: mode,
                ..Default::default()
            };
            let mut miss_task = read_write_cache
                .task_cache(TaskCacheContext {
                    task_definition: &miss_def,
                    package_context: &app_ctx,
                    task_id: TaskId::new("app", "build"),
                    hash: "miss-hash",
                })
                .unwrap();
            assert!(miss_task.exists().await.unwrap().is_none());
            let (sink, mut handle) = recording_handle_for("app#build");
            assert!(
                miss_task
                    .restore_outputs(&mut handle)
                    .await
                    .unwrap()
                    .is_none()
            );
            let expected_miss = expected_miss_or_bypass_status(
                "cache miss, executing",
                "miss-hash",
                mode,
                errors_only_show_hash,
            );
            assert_eq!(
                sink.output_string(),
                if expected_miss.is_empty() {
                    String::new()
                } else {
                    format!("{expected_miss}\n")
                },
                "miss output mode={mode:?} show_hash={errors_only_show_hash}"
            );
            assert_eq!(
                sink.cache_statuses(),
                vec![(
                    "app#build".to_string(),
                    expected_miss,
                    CacheOutcome::Miss,
                    log_output_logs(mode),
                )]
            );

            for (bypass_label, task_cache_enabled, local_read) in [
                ("task cache=false", false, true),
                ("reads disabled", true, false),
            ] {
                let _ = log_file_path.remove_file();
                let bypass_cache = build_run_cache(
                    &repo_root,
                    run_opts,
                    CacheActions {
                        read: local_read,
                        write: true,
                    },
                    CacheActions::disabled(),
                    None,
                    ColorConfig::new(true),
                    false,
                );
                let bypass_def = TaskDefinition {
                    cache: task_cache_enabled,
                    output_logs: mode,
                    ..Default::default()
                };
                let mut bypass_task = bypass_cache
                    .task_cache(TaskCacheContext {
                        task_definition: &bypass_def,
                        package_context: &app_ctx,
                        task_id: TaskId::new("app", "build"),
                        hash: "hit-hash",
                    })
                    .unwrap();
                assert!(
                    bypass_task.exists().await.unwrap().is_none(),
                    "{bypass_label}: exists must return None"
                );
                let (sink, mut handle) = recording_handle_for("app#build");
                assert!(
                    bypass_task
                        .restore_outputs(&mut handle)
                        .await
                        .unwrap()
                        .is_none(),
                    "{bypass_label}: restore must bypass cached artifact"
                );
                assert!(
                    !log_file_path.exists(),
                    "{bypass_label}: bypass must not restore cached log file"
                );
                let expected_bypass = expected_miss_or_bypass_status(
                    "cache bypass, force executing",
                    "hit-hash",
                    mode,
                    errors_only_show_hash,
                );
                assert_eq!(
                    sink.output_string(),
                    if expected_bypass.is_empty() {
                        String::new()
                    } else {
                        format!("{expected_bypass}\n")
                    },
                    "{bypass_label} mode={mode:?} show_hash={errors_only_show_hash}"
                );
                assert_eq!(
                    sink.cache_statuses(),
                    vec![(
                        "app#build".to_string(),
                        expected_bypass,
                        CacheOutcome::Miss,
                        log_output_logs(mode),
                    )]
                );
            }

            for writes_enabled in [true, false] {
                let _ = log_file_path.remove_file();
                let hit_cache = build_run_cache(
                    &repo_root,
                    run_opts,
                    CacheActions {
                        read: true,
                        write: writes_enabled,
                    },
                    CacheActions::disabled(),
                    None,
                    ColorConfig::new(true),
                    false,
                );
                let hit_def = TaskDefinition {
                    output_logs: mode,
                    ..Default::default()
                };
                let mut hit_task = hit_cache
                    .task_cache(TaskCacheContext {
                        task_definition: &hit_def,
                        package_context: &app_ctx,
                        task_id: TaskId::new("app", "build"),
                        hash: "hit-hash",
                    })
                    .unwrap();
                assert!(hit_task.exists().await.unwrap().is_some());
                let (sink, mut handle) = recording_handle_for("app#build");
                assert!(
                    hit_task
                        .restore_outputs(&mut handle)
                        .await
                        .unwrap()
                        .is_some()
                );
                assert_eq!(
                    log_file_path.read_to_string().unwrap(),
                    "cached-line-1\ncached-line-2\n"
                );

                let (expected_status, replays) =
                    expected_hit_status("", "hit-hash", mode, errors_only_show_hash);
                let mut expected_output = if expected_status.is_empty() {
                    String::new()
                } else {
                    format!("{expected_status}\n")
                };
                if replays {
                    expected_output.push_str("cached-line-1\ncached-line-2\n");
                }
                assert_eq!(
                    sink.output_string(),
                    expected_output,
                    "cache hit mode={mode:?} show_hash={errors_only_show_hash} \
                     writes={writes_enabled}"
                );
                assert_eq!(
                    sink.cache_statuses(),
                    vec![(
                        "app#build".to_string(),
                        expected_status,
                        CacheOutcome::Hit,
                        log_output_logs(mode),
                    )]
                );
            }

            log_file_path.ensure_dir().unwrap();
            log_file_path.create_with_contents("on-disk-log\n").unwrap();
            let watcher_cache = build_run_cache(
                &repo_root,
                run_opts,
                CacheActions::enabled(),
                CacheActions::disabled(),
                Some(Arc::new(MockOutputWatcher::returning_no_changes())),
                ColorConfig::new(true),
                false,
            );
            let watcher_def = TaskDefinition {
                output_logs: mode,
                ..Default::default()
            };
            let mut watcher_task = watcher_cache
                .task_cache(TaskCacheContext {
                    task_definition: &watcher_def,
                    package_context: &app_ctx,
                    task_id: TaskId::new("app", "build"),
                    hash: "hit-hash",
                })
                .unwrap();
            let (sink, mut handle) = recording_handle_for("app#build");
            assert!(
                watcher_task
                    .restore_outputs(&mut handle)
                    .await
                    .unwrap()
                    .is_some()
            );
            let (expected_status, replays) = expected_hit_status(
                " (outputs already on disk)",
                "hit-hash",
                mode,
                errors_only_show_hash,
            );
            let mut expected_output = if expected_status.is_empty() {
                String::new()
            } else {
                format!("{expected_status}\n")
            };
            if replays {
                expected_output.push_str("on-disk-log\n");
            }
            assert_eq!(
                sink.output_string(),
                expected_output,
                "watcher on-disk hit mode={mode:?} show_hash={errors_only_show_hash}"
            );
            assert_eq!(
                sink.cache_statuses(),
                vec![(
                    "app#build".to_string(),
                    expected_status,
                    CacheOutcome::Hit,
                    log_output_logs(mode),
                )]
            );
        }
    }

    let _ = log_file_path.remove_file();
    let mut no_log_hit = warmer_cache
        .task_cache(TaskCacheContext {
            task_definition: &no_log_def,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "no-log-hash",
        })
        .unwrap();
    let (sink, mut handle) = recording_handle_for("app#build");
    assert!(
        no_log_hit
            .restore_outputs(&mut handle)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(dist_file.read_to_string().unwrap(), "artifact-only");
    assert!(!log_file_path.exists());
    assert_eq!(
        sink.output_string(),
        "cache hit, replaying logs no-log-hash\n"
    );

    let dry_run_cache = build_run_cache(
        &repo_root,
        RunCacheOpts::default(),
        CacheActions::enabled(),
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        true,
    );
    let dry_hit = dry_run_cache
        .task_cache(TaskCacheContext {
            task_definition: &warm_def,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "hit-hash",
        })
        .unwrap();
    assert!(dry_hit.exists().await.unwrap().is_some());
    let dry_disabled = dry_run_cache
        .task_cache(TaskCacheContext {
            task_definition: &TaskDefinition {
                cache: false,
                ..Default::default()
            },
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "hit-hash",
        })
        .unwrap();
    assert!(dry_disabled.exists().await.unwrap().is_none());
}

#[tokio::test]
async fn on_error_replays_only_for_errors_only_and_respects_show_hash() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    let graph = javascript_graph(&repo_root, "packages").await;
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();

    for mode in ALL_MODES {
        for errors_only_show_hash in [false, true] {
            for log_file_present in [false, true] {
                let cache = build_run_cache(
                    &repo_root,
                    RunCacheOpts {
                        task_output_logs_override: None,
                        errors_only_show_hash,
                    },
                    CacheActions::enabled(),
                    CacheActions::disabled(),
                    None,
                    ColorConfig::new(true),
                    false,
                );
                let definition = TaskDefinition {
                    output_logs: mode,
                    ..Default::default()
                };
                let task = cache
                    .task_cache(TaskCacheContext {
                        task_definition: &definition,
                        package_context: &app_ctx,
                        task_id: TaskId::new("app", "build"),
                        hash: "err-hash",
                    })
                    .unwrap();
                let _ = task.log_file_path.remove_file();
                if log_file_present {
                    task.log_file_path.ensure_dir().unwrap();
                    task.log_file_path
                        .create_with_contents("failure-line\n")
                        .unwrap();
                }

                let (sink, mut handle) = recording_handle_for("app#build");
                task.on_error(&mut handle).unwrap();

                match mode {
                    OutputLogsMode::ErrorsOnly if !errors_only_show_hash => {
                        let expected_output = if log_file_present {
                            "cache miss, executing err-hash\nfailure-line\n"
                        } else {
                            "cache miss, executing err-hash\n"
                        };
                        assert_eq!(sink.output_string(), expected_output);
                        assert_eq!(
                            sink.cache_statuses(),
                            vec![(
                                "app#build".to_string(),
                                "cache miss, executing err-hash".to_string(),
                                CacheOutcome::Miss,
                                OutputLogs::ErrorsOnly,
                            )]
                        );
                    }
                    OutputLogsMode::ErrorsOnly => {
                        let expected_output = if log_file_present {
                            "failure-line\n"
                        } else {
                            ""
                        };
                        assert_eq!(sink.output_string(), expected_output);
                        assert!(sink.cache_statuses().is_empty());
                    }
                    OutputLogsMode::Full
                    | OutputLogsMode::NewOnly
                    | OutputLogsMode::HashOnly
                    | OutputLogsMode::None => {
                        assert!(
                            sink.output_string().is_empty(),
                            "non-errors-only mode {mode:?} must not replay on_error"
                        );
                        assert!(sink.cache_statuses().is_empty());
                    }
                }
            }
        }
    }

    let read_only_cache = build_run_cache(
        &repo_root,
        RunCacheOpts::default(),
        CacheActions {
            read: true,
            write: false,
        },
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        false,
    );
    let definition = TaskDefinition {
        output_logs: OutputLogsMode::ErrorsOnly,
        ..Default::default()
    };
    let mut task = read_only_cache
        .task_cache(TaskCacheContext {
            task_definition: &definition,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "readonly-errors-only",
        })
        .unwrap();
    let _ = task.log_file_path.remove_file();
    let mut live = Vec::new();
    {
        let mut writer = task.output_writer(&mut live).unwrap();
        writer.write_all(b"stderr boom\n").unwrap();
        writer.flush().unwrap();
    }
    assert!(live.is_empty());
    let (sink, mut handle) = recording_handle_for("app#build");
    task.on_error(&mut handle).unwrap();
    assert_eq!(
        sink.output_string(),
        "cache miss, executing readonly-errors-only\nstderr boom\n"
    );
    task.save_outputs(Duration::from_millis(5)).await.unwrap();
    read_only_cache.cache.wait().await.unwrap();
    assert!(task.exists().await.unwrap().is_none());
}

#[tokio::test]
async fn write_only_cache_bypasses_reads_and_persists_new_logs_for_later_readers() {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    let graph = javascript_graph(&repo_root, "packages").await;
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();
    let definition = TaskDefinition {
        output_logs: OutputLogsMode::Full,
        ..Default::default()
    };

    let rw_cache = build_run_cache(
        &repo_root,
        RunCacheOpts::default(),
        CacheActions::enabled(),
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        false,
    );
    let mut first = rw_cache
        .task_cache(TaskCacheContext {
            task_definition: &definition,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "force-hash",
        })
        .unwrap();
    {
        let mut writer = first.output_writer(std::io::sink()).unwrap();
        writer.write_all(b"stale-log\n").unwrap();
        writer.flush().unwrap();
    }
    first.save_outputs(Duration::from_millis(5)).await.unwrap();
    rw_cache.cache.wait().await.unwrap();

    let write_only = build_run_cache(
        &repo_root,
        RunCacheOpts::default(),
        CacheActions {
            read: false,
            write: true,
        },
        CacheActions::disabled(),
        None,
        ColorConfig::new(true),
        false,
    );
    let mut forced = write_only
        .task_cache(TaskCacheContext {
            task_definition: &definition,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "force-hash",
        })
        .unwrap();
    let (sink, mut handle) = recording_handle_for("app#build");
    assert!(forced.restore_outputs(&mut handle).await.unwrap().is_none());
    assert_eq!(
        sink.output_string(),
        "cache bypass, force executing force-hash\n"
    );
    {
        let mut writer = forced.output_writer(std::io::sink()).unwrap();
        writer.write_all(b"fresh-log\n").unwrap();
        writer.flush().unwrap();
    }
    forced.save_outputs(Duration::from_millis(5)).await.unwrap();
    write_only.cache.wait().await.unwrap();
    forced.log_file_path.remove_file().unwrap();

    let mut reader = rw_cache
        .task_cache(TaskCacheContext {
            task_definition: &definition,
            package_context: &app_ctx,
            task_id: TaskId::new("app", "build"),
            hash: "force-hash",
        })
        .unwrap();
    let (sink, mut handle) = recording_handle_for("app#build");
    assert!(reader.restore_outputs(&mut handle).await.unwrap().is_some());
    assert_eq!(
        sink.output_string(),
        "cache hit, replaying logs force-hash\nfresh-log\n"
    );
}
