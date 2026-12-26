use super::*;

#[cfg(any(unix, windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_external_help_rejects_cache_overlap_before_fetch_cold_and_warm() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let safe_help = stdx::test_temp::tempdir().unwrap();
    let mut env = clean_env(cache.path(), runtime.path());
    env.set(platform_help::installed::CACHE_DIR_ENV, safe_help.path());
    let root = project.path();
    let extension = root.join("extensions/provider-b");
    let alias = root.join("help-alias");
    link_directory(&extension, &alias);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let received = requests.clone();
    let mock = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            received.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let config = root.join("bsl-analyzer.toml");
    let mut file = std::fs::OpenOptions::new().append(true).open(config).unwrap();
    writeln!(file, "\n[platform_help]\nsource='external'\nurl='http://{address}/manifest.json'")
        .unwrap();
    drop(file);
    let reject = || {
        let before = requests.load(Ordering::SeqCst);
        for output in [extension.join("help"), alias.join("help")] {
            expect_rejection(
                mcp_command(root, PROVIDER_B).env(platform_help::installed::CACHE_DIR_ENV, output),
                "overlap",
            );
        }
        assert!(!extension.join("help").exists());
        assert_eq!(requests.load(Ordering::SeqCst), before);
    };

    reject();
    assert!(backend_markers(runtime.path()).is_empty());
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    let (client, child) = mcp_client(root).await;
    assert!(requests.load(Ordering::SeqCst) > 0, "safe cache reached the help endpoint");
    reject();
    let markers =
        wait_for_broker_markers(runtime.path(), "external help overlap", |m| owner_starts(m) >= 1)
            .await;
    assert_eq!(owner_starts(&markers), 1);
    check_target(
        &card(&client, &root.join(CALLER_PATH), CONSUMER, "ДатьСтроку").await,
        "Строка",
        "extensions/provider-a",
    );
    close_broker_client(client, child).await;
    mock.abort();
}
