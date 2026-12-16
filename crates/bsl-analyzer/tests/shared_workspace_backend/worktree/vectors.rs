use super::*;
use std::sync::{Arc, Mutex};

const PRIVATE: &str = "PrivateBranchMarker314";
const UPDATED: &str = "SavedBranchMarker628";
const NEIGHBOR: &str = "NeighborBranchMarker942";
const QUESTION: &str = "violet orbit nebula";
const DOC_PREFIX: &str = "fixture document: ";
const QUERY_PREFIX: &str = "fixture query: ";

/// The receipt contains only the JSON body, measured before deserialization.
struct Receipt {
    inputs: Vec<String>,
    bytes: u64,
}

struct Endpoint {
    addr: std::net::SocketAddr,
    receipts: Arc<Mutex<Vec<Receipt>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Endpoint {
    fn start() -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let receipts = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&receipts);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let worker = std::thread::spawn(move || loop {
            let (mut stream, _) = listener.accept().unwrap();
            if stopped.load(Ordering::Acquire) {
                break;
            }
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let request = read_http_request(&mut stream).unwrap();
            let (headers, body) = request.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("POST /v1/embeddings "));
            assert!(!headers.lines().any(|h| h.to_ascii_lowercase().starts_with("authorization:")));
            let inputs: Vec<String> = serde_json::from_value(
                serde_json::from_str::<Value>(body).unwrap()["input"].clone(),
            )
            .unwrap();
            let data: Vec<_> = inputs
                .iter()
                .enumerate()
                .map(|(index, input)| {
                    let vector = if input.contains(PRIVATE) || input.contains(QUESTION) {
                        [1., 0., 0.]
                    } else {
                        [0., 1., 0.]
                    };
                    json!({"index":index, "embedding":vector})
                })
                .collect();
            seen.lock().unwrap().push(Receipt { inputs, bytes: body.len() as u64 });
            let response = json!({"data":data}).to_string();
            let _ = write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response);
        });
        Self { addr, receipts, stop, worker: Some(worker) }
    }

    fn document_cost(&self, marker: &str) -> (u64, u64) {
        // An exact user question may name the private method. Any other input
        // containing that name is source traffic, whatever prefix it used.
        let question = format!("{QUERY_PREFIX}{marker}");
        self.receipts
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.inputs.iter().any(|s| s != &question && s.contains(marker)))
            .fold((0, 0), |(count, bytes), r| (count + 1, bytes + r.bytes))
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        // Keep the original assertion if the HTTP worker and the test both failed.
        let joined = self.worker.take().unwrap().join();
        if !std::thread::panicking() {
            joined.unwrap();
        }
    }
}

fn save(root: &Path, provider: &str, name: &str) {
    std::fs::write(
        root.join("extensions").join(provider).join(MODULE),
        format!("&НаСервере\nФункция {name}() Экспорт\n Возврат \"сохранено\";\nКонецФункции\n"),
    )
    .unwrap();
}

async fn search(client: &Client, query: &str) -> Value {
    answer(client, "search", json!({"action":"search_code","query":query,"limit":20})).await
}

async fn wait_search(client: &Client, query: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let deadline =
        tokio::time::Instant::now() + test_utils::wait::hang_guard(Duration::from_secs(90));
    loop {
        let reply = search(client, query).await;
        if ready(&reply) {
            return reply;
        }
        assert!(tokio::time::Instant::now() < deadline, "search never converged: {reply}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn session_hit(reply: &Value, name: &str) -> bool {
    reply["hits"]
        .as_array()
        .is_some_and(|hits| hits.iter().any(|h| h["symbol"] == name && h["origin"] == "session"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_vector_consent_charges_only_the_connection_that_sent_documents() {
    let _lock = PROTOCOL_ENV_LOCK.lock().await;
    let project = copy_fixture("shared_workspace_analysis_s6");
    let root = project.path();
    let cache = stdx::test_temp::tempdir().unwrap();
    let runtime = stdx::test_temp::socket_tempdir().unwrap();
    let endpoint = Endpoint::start();
    let mut env = clean_env(cache.path(), runtime.path());
    env.set("XDG_CACHE_HOME", runtime.path().join("xdg-cache"));
    env.set("XDG_CONFIG_HOME", runtime.path().join("xdg-config"));
    env.set("XDG_STATE_HOME", runtime.path().join("xdg-state"));
    for name in [
        "BSL_PLATFORM_HELP_CORPUS",
        "BSL_SEARCH_BASELINE_CONFIG",
        "BSL_SEARCH_BASELINE_PG_SCHEMA",
        "BSL_SEARCH_REFERENCE_PG_SCHEMA",
        "EMBEDDING_PROVIDER",
        "EMBEDDING_MAX_INPUT_TOKENS",
        "EMBEDDING_TOKENIZER_FILE",
        "EMBEDDING_TOKENIZER_SHA256",
        mcp_server::broker::EMBEDDING_QUERY_PREFIX_ENV,
        mcp_server::broker::EMBEDDING_DOCUMENT_PREFIX_ENV,
        mcp_server::broker::EMBEDDING_MAX_INPUT_TOKENS_ENV,
        mcp_server::broker::EMBEDDING_TOKENIZER_FILE_ENV,
        mcp_server::broker::EMBEDDING_TOKENIZER_SHA256_ENV,
    ] {
        env.remove(name);
    }
    for (name, value) in [
        ("NO_PROXY", "127.0.0.1"),
        ("no_proxy", "127.0.0.1"),
        ("EMBEDDING_MODEL", "fixture-vectors"),
        ("EMBEDDING_DIM", "3"),
        ("EMBEDDING_CONCURRENCY", "1"),
        ("EMBEDDING_BATCH_SIZE", "16"),
        ("EMBEDDING_MAX_REQUEST_BYTES", "65536"),
        ("EMBEDDING_DOCUMENT_PREFIX", DOC_PREFIX),
        ("EMBEDDING_QUERY_PREFIX", QUERY_PREFIX),
    ] {
        env.set(name, value);
    }
    env.set("EMBEDDING_URL", format!("http://{}", endpoint.addr));
    save(root, "provider-b", PRIVATE);
    save(root, "provider-c", NEIGHBOR);

    let (main, main_child) = mcp_client(root).await;
    wait_search(&main, "ДатьСтроку", |r| {
        r["hits"].as_array().is_some_and(|hits| hits.iter().any(|h| h["symbol"] == "ДатьСтроку"))
    })
    .await;
    let (without, without_child) =
        mcp_client_with_args(root, "broker", &["--worktree-extension", PROVIDER_B]).await;
    let no = wait_search(&without, PRIVATE, |r| session_hit(r, PRIVATE)).await;
    assert_eq!(no["worktree_vectors"]["requests"], 0, "{no}");
    assert_eq!(endpoint.document_cost(PRIVATE), (0, 0));
    close_broker_client(without, without_child).await;

    let (neighbor, neighbor_child) =
        mcp_client_with_args(root, "broker", &["--worktree-extension", PROVIDER_C]).await;
    let (paid, paid_child) = mcp_client_with_args(
        root,
        "broker",
        &["--worktree-extension", PROVIDER_B, "--worktree-vector-budget", "1:65536"],
    )
    .await;
    let hit = wait_search(&paid, QUESTION, |r| {
        r["hits"].as_array().is_some_and(|hits| {
            hits.iter()
                .any(|h| h["symbol"] == PRIVATE && h["origin"] == "session" && h["modality"] == "S")
        })
    })
    .await;
    let (requests, bytes) = endpoint.document_cost(PRIVATE);
    assert_eq!(requests, 1);
    assert!(bytes > 0);
    assert_eq!(hit["worktree_vectors"]["requests"], requests);
    assert_eq!(hit["worktree_vectors"]["bytes"], bytes);
    assert_eq!(hit["worktree_vectors"]["embedded"], 1);
    let sibling = wait_search(&neighbor, NEIGHBOR, |r| session_hit(r, NEIGHBOR)).await;
    assert_eq!(sibling["worktree_vectors"]["bytes"], 0);
    assert_eq!(sibling["worktree_vectors"]["requests"], 0);
    assert_eq!(endpoint.document_cost(NEIGHBOR), (0, 0));

    save(root, "provider-b", UPDATED);
    let updated = wait_search(&paid, UPDATED, |r| {
        session_hit(r, UPDATED) && r["worktree_vectors"]["reason"] == "vector_budget_exhausted"
    })
    .await;
    assert_eq!(updated["worktree_vectors"]["embedded"], 0);
    assert_eq!(updated["worktree_vectors"]["requests"], requests);
    assert_eq!(updated["worktree_vectors"]["bytes"], bytes);
    assert_eq!(endpoint.document_cost(UPDATED), (0, 0));

    close_broker_client(paid, paid_child).await;
    close_broker_client(neighbor, neighbor_child).await;
    for marker in [PRIVATE, UPDATED, NEIGHBOR] {
        let result = search(&main, marker).await;
        assert!(
            result["hits"].as_array().unwrap().iter().all(|h| h["symbol"] != marker
                && h["root_id"] != "extensions/provider-b"
                && h["root_id"] != "extensions/provider-c"),
            "{result}"
        );
    }
    assert_eq!(endpoint.document_cost(PRIVATE), (requests, bytes));
    assert_eq!(endpoint.document_cost(UPDATED), (0, 0));
    assert_eq!(endpoint.document_cost(NEIGHBOR), (0, 0));
    let stores: Vec<_> = walkdir::WalkDir::new(cache.path())
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name() == "bsl-search.db")
        .collect();
    assert_eq!(stores.len(), 1, "all connections must share one persistent code index");
    let stored = bsl_search::Store::open_reader(stores[0].path())
        .unwrap()
        .load_indexed_documents(Some("code"))
        .unwrap();
    assert!(
        stored
            .iter()
            .any(|d| d.root_id == "extensions/provider-a" && d.symbol_name == "ДатьСтроку"),
        "the persistent index must contain the ordinary extension"
    );
    assert!(
        stored.iter().all(|d| [PRIVATE, UPDATED, NEIGHBOR]
            .iter()
            .all(|marker| !d.text.contains(marker))
            && d.root_id != "extensions/provider-b"
            && d.root_id != "extensions/provider-c"),
        "session roots or document bodies were stored in the shared index"
    );
    eprintln!("Verified session document traffic: {requests} request, {bytes} JSON bytes; neighboring and over-budget documents: 0");
    close_broker_client(main, main_child).await;
}
