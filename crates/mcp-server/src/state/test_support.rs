use std::env;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

impl super::SharedState {
    /// Install a graph whose lifecycle is controlled by the test, not the boot worker.
    pub(crate) fn with_graph_for_test(mut self, graph: crate::graph::GraphState) -> Self {
        self.graph = graph;
        self
    }

    /// A workspace backend holding nothing but `lease`, a claim already made over `root`'s
    /// caches. No owner is started — no graph, search or watcher — so with a lease from
    /// [`crate::workspace_lease::WorkspaceLease::claim_cache_without_heartbeat`] nothing else
    /// asks the lease anything, or holds its lock, while a stand does.
    pub(crate) fn leased_workspace_for_test(
        root: std::path::PathBuf,
        lease: crate::workspace_lease::WorkspaceLease,
    ) -> Self {
        let mut state = Self::shared(bsl_platform::ProcessPlatform::instance());
        state.workspace_root = Some(root);
        state.workspace_lease = lease;
        state
    }
}

static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Take the process-wide serialization lock used by tests that toggle a global — an
/// environment variable, a forced-failure seam.
///
/// The lock guards nothing but the right to run alone: there is no state under it for a
/// panic to leave half-written, so the poison flag carries no information. Honouring it
/// would only make ONE failing test re-report itself as a failure in every test that later
/// takes the lock, burying the one panic that actually happened under a pile of
/// `PoisonError`s naming innocent tests.
pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
    ENV_LOCK.get_or_init(|| Mutex::new(())).lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct EnvVarGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    pub(crate) fn set(key: &'static str, value: &str) -> Self {
        let previous = env::var_os(key);
        env::set_var(key, value);
        Self { key, previous }
    }

    pub(crate) fn unset(key: &'static str) -> Self {
        let previous = env::var_os(key);
        env::remove_var(key);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        if let Some(value) = self.previous.take() {
            env::set_var(self.key, value);
        } else {
            env::remove_var(self.key);
        }
    }
}

pub(super) use fixtures::{mock_embedding_env, write_common_module, write_common_module_tree};
pub(crate) use fixtures::{
    mock_semantic_config, spawn_failing_after_embedding_server, spawn_latched_embedding_server,
    spawn_mock_embedding_server, spawn_recording_embedding_server, EmbeddingRequests,
};

/// Explicit local fixtures for the handler acceptance tests: no environment changes,
/// cache discovery, resident graph or filesystem watcher is needed by these search routes.
pub(crate) fn payload_workspace_state(engine: bsl_search::SearchEngine) -> super::SharedState {
    let state = super::SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.search_engine.lock().unwrap() = Some(engine);
    *state.semantic_runtime.lock().unwrap() = super::SemanticRuntimeStatus::Indexing;
    state
}

pub(crate) fn payload_reference_state(
    engine: Option<bsl_search::SearchEngine>,
    runtime: super::SemanticRuntimeStatus,
) -> super::SharedState {
    let mut state = super::SharedState::shared(bsl_platform::ProcessPlatform::instance());
    *state.reference_search.lifecycle.lock().unwrap() = if engine.is_some() {
        super::ReferenceSearchLifecycle::Ready
    } else {
        super::ReferenceSearchLifecycle::Loading
    };
    *state.reference_search.engine.lock().unwrap() = engine;
    *state.reference_search.semantic_runtime.lock().unwrap() = runtime;
    state.search_engine = state.reference_search.engine.clone();
    state.semantic_runtime = state.reference_search.semantic_runtime.clone();
    state.index_progress = state.reference_search.progress.clone();
    state.baseline = crate::baseline::DeferredBaselineRuntime::absent();
    state.reference_search.baseline = crate::baseline::DeferredBaselineRuntime::absent();
    state
}

/// Workspace docs share the reference resident but keep a separate workspace verdict.
pub(crate) fn payload_workspace_reference_state(
    reference: &super::SharedState,
) -> super::SharedState {
    let mut state = reference.clone();
    state.semantic_runtime = std::sync::Arc::new(Mutex::new(super::SemanticRuntimeStatus::Ready));
    state
}

/// Reference fixture already in `Failed`, with no filesystem cache or background worker.
pub(crate) fn payload_failed_reference_state(
    reason_code: &str,
    message: &str,
) -> super::SharedState {
    let state = payload_reference_state(None, super::SemanticRuntimeStatus::Disabled);
    *state.reference_search.lifecycle.lock().unwrap() = super::ReferenceSearchLifecycle::Failed {
        message: message.to_owned(),
        reason_code: reason_code.to_owned(),
    };
    state
}

/// Exercise the production MCP background owner with an explicit fixture configuration.
pub(crate) fn payload_start_embed(
    state: &super::SharedState,
    db_path: &std::path::Path,
    config: bsl_search::SearchConfig,
) {
    super::SharedState::spawn_embed_pass(
        state.search_engine.clone(),
        state.owners.clone(),
        state.semantic_runtime.clone(),
        state.index_progress.clone(),
        state.embed_flight.clone(),
        state.workspace_lease.clone(),
        db_path.to_path_buf(),
        config,
        super::bootstrap::DEFAULT_EMBEDDING_PUBLISH_RETRY_BUDGET,
    );
}

#[cfg(test)]
mod fixtures {
    use super::EnvVarGuard;
    use std::fs;
    /// First byte offset of `needle` in `haystack`, or `None`.
    pub(super) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    /// A minimal in-process HTTP embedding endpoint: answers `POST /v1/embeddings` with one
    /// fixed vector per input, so the real `Embedder` produces deterministic vectors without
    /// a live service. Returns the base URL; the detached server thread stops on process exit.
    pub(crate) fn spawn_mock_embedding_server(vector: Vec<f32>) -> String {
        serve_embeddings(move |_, inputs| vec![vector.clone(); inputs.len().max(1)])
    }

    /// An embedding endpoint a test can HOLD: the request arrives, the responder waits, and the
    /// test decides when the answer lands. It exists to prove ordering — what the daemon serves
    /// while a remote embed is in flight — rather than elapsed time.
    pub(crate) struct EmbeddingLatch {
        arrived: std::sync::Mutex<usize>,
        arrived_cv: std::sync::Condvar,
        inputs: std::sync::Mutex<Vec<String>>,
        open: std::sync::Mutex<bool>,
        open_cv: std::sync::Condvar,
    }

    impl EmbeddingLatch {
        fn new() -> Self {
            Self {
                arrived: std::sync::Mutex::new(0),
                arrived_cv: std::sync::Condvar::new(),
                inputs: std::sync::Mutex::new(Vec::new()),
                open: std::sync::Mutex::new(false),
                open_cv: std::sync::Condvar::new(),
            }
        }

        fn arrive_and_wait(&self, inputs: &[String]) {
            {
                let mut arrived = self.arrived.lock().unwrap();
                *arrived += 1;
                self.inputs.lock().unwrap().extend(inputs.iter().cloned());
                self.arrived_cv.notify_all();
            }
            let mut open = self.open.lock().unwrap();
            while !*open {
                open = self.open_cv.wait(open).unwrap();
            }
        }

        /// Block until the endpoint has received at least one embedding batch.
        pub(crate) fn wait_for_request(&self) {
            let mut arrived = self.arrived.lock().unwrap();
            while *arrived == 0 {
                let (next, timeout) = self
                    .arrived_cv
                    .wait_timeout(
                        arrived,
                        test_utils::wait::hang_guard(std::time::Duration::from_secs(10)),
                    )
                    .unwrap();
                arrived = next;
                assert!(!timeout.timed_out(), "the embedding endpoint never received a batch");
            }
        }

        /// Embedding batches the endpoint has received so far.
        pub(crate) fn request_count(&self) -> usize {
            *self.arrived.lock().unwrap()
        }

        /// Every text the endpoint was asked to embed, in arrival order.
        pub(crate) fn recorded_inputs(&self) -> Vec<String> {
            self.inputs.lock().unwrap().clone()
        }

        /// Let the held answer through.
        pub(crate) fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.open_cv.notify_all();
        }
    }

    /// [`spawn_mock_embedding_server`] whose answers wait for [`EmbeddingLatch::release`].
    pub(crate) fn spawn_latched_embedding_server(
        vector: Vec<f32>,
    ) -> (String, std::sync::Arc<EmbeddingLatch>) {
        let latch = std::sync::Arc::new(EmbeddingLatch::new());
        let gate = std::sync::Arc::clone(&latch);
        let url = serve_embeddings(move |request_line, inputs| {
            if request_line.starts_with("POST ") && !inputs.is_empty() {
                gate.arrive_and_wait(inputs);
            }
            vec![vector.clone(); inputs.len().max(1)]
        });
        (url, latch)
    }

    /// An endpoint that answers the first `succeed` batches with `vector` and every later one
    /// with an all-zero vector, which the client rejects as an invalid response. It records every
    /// text it was asked to embed, so a test can prove that a batch paid for before the failure
    /// survived it.
    pub(crate) fn spawn_failing_after_embedding_server(
        succeed: usize,
        vector: Vec<f32>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let accepted = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let recorded: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let counter = std::sync::Arc::clone(&accepted);
        let log = std::sync::Arc::clone(&recorded);
        let zero = vec![0.0; vector.len()];
        let url = serve_embeddings(move |request_line, inputs| {
            if !request_line.starts_with("POST ") || inputs.is_empty() {
                return vec![vector.clone()];
            }
            log.lock().unwrap().extend(inputs.iter().cloned());
            let mut accepted = counter.lock().unwrap();
            *accepted += 1;
            let answer = if *accepted <= succeed { vector.clone() } else { zero.clone() };
            vec![answer; inputs.len()]
        });
        (url, recorded)
    }

    /// What a recording endpoint was asked: every text sent for embedding, in arrival order,
    /// and the requests that carried no input (health and model probes).
    #[derive(Default)]
    pub(crate) struct EmbeddingRequests {
        pub(crate) inputs: Vec<String>,
        pub(crate) probes: usize,
    }

    /// [`spawn_mock_embedding_server`] that records the texts it embeds. Every input gets a
    /// vector of its own, numbered in arrival order, so a vector that survives a restart is
    /// told apart from one paid for again.
    pub(crate) fn spawn_recording_embedding_server(
    ) -> (String, std::sync::Arc<std::sync::Mutex<EmbeddingRequests>>) {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(EmbeddingRequests::default()));
        let recorder = requests.clone();
        let url = serve_embeddings(move |request_line, inputs| {
            let mut requests = recorder.lock().unwrap();
            if !request_line.starts_with("POST ") || inputs.is_empty() {
                requests.probes += 1;
                return vec![vec![1.0, 0.0, 0.0]];
            }
            inputs
                .iter()
                .map(|input| {
                    requests.inputs.push(input.clone());
                    vec![1.0, requests.inputs.len() as f32, 0.5]
                })
                .collect()
        });
        (url, requests)
    }

    fn serve_embeddings(
        respond: impl Fn(&str, &[String]) -> Vec<Vec<f32>> + Send + 'static,
    ) -> String {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let mut header_end: Option<usize> = None;
                let mut content_len = 0usize;
                loop {
                    let n = match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                            for line in headers.lines() {
                                if let Some(v) = line.strip_prefix("content-length:") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if header_end.is_some_and(|he| buf.len() >= he + content_len) {
                        break;
                    }
                }
                let request_line =
                    String::from_utf8_lossy(&buf).lines().next().unwrap_or_default().to_owned();
                let body = header_end.map(|he| &buf[he..]).unwrap_or(&[]);
                let inputs: Vec<String> = serde_json::from_slice::<serde_json::Value>(body)
                    .ok()
                    .and_then(|v| {
                        v.get("input").and_then(|i| {
                            i.as_array().map(|a| {
                                a.iter()
                                    .map(|t| t.as_str().unwrap_or_default().to_owned())
                                    .collect()
                            })
                        })
                    })
                    .unwrap_or_default();
                let data: Vec<serde_json::Value> = respond(&request_line, &inputs)
                    .into_iter()
                    .enumerate()
                    .map(|(i, embedding)| serde_json::json!({ "index": i, "embedding": embedding }))
                    .collect();
                let resp_body = serde_json::json!({ "data": data }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body,
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}")
    }

    /// A semantic `SearchConfig` pointed at `base_url`, dim 3.
    pub(crate) fn mock_semantic_config(base_url: &str) -> bsl_search::SearchConfig {
        bsl_search::SearchConfig {
            embedder: bsl_search::EmbedderConfig {
                base_url: base_url.to_owned(),
                model: "test-model".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: bsl_search::EmbeddingExecutionPolicy::default(),
        }
    }

    /// Point `Self::embedding_config()` (env-driven) at the mock server for the duration of a
    /// test. Returns the guards (kept alive by the caller) plus the shared env lock guard.
    pub(in crate::state) fn mock_embedding_env(base_url: &str) -> Vec<EnvVarGuard> {
        vec![
            EnvVarGuard::set("BSL_TEST_EMBEDDING", "1"),
            EnvVarGuard::set("EMBEDDING_URL", base_url),
            EnvVarGuard::set("EMBEDDING_MODEL", "test-model"),
            EnvVarGuard::set("EMBEDDING_DIM", "3"),
        ]
    }

    /// A minimal CommonModule descriptor + body under `root`, so the module is declared and
    /// its method resolves to a durable graph id (`method/common/<name>/<method>`).
    pub(in crate::state) fn write_common_module(root: &std::path::Path, name: &str, body: &str) {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
	<CommonModule uuid="00000000-0000-0000-0000-0000000000{id:02}">
		<Properties>
			<Name>{name}</Name>
			<Global>false</Global>
			<ClientManagedApplication>false</ClientManagedApplication>
			<Server>true</Server>
			<ExternalConnection>false</ExternalConnection>
			<ClientOrdinaryApplication>false</ClientOrdinaryApplication>
			<ServerCall>false</ServerCall>
			<Privileged>false</Privileged>
			<ReturnValuesReuse>DontUse</ReturnValuesReuse>
		</Properties>
	</CommonModule>
</MetaDataObject>"#,
            id = name.len(),
        );
        let xml_path = root.join(format!("CommonModules/{name}.xml"));
        fs::create_dir_all(xml_path.parent().unwrap()).unwrap();
        fs::write(&xml_path, xml).unwrap();
        let module_path = root.join(format!("CommonModules/{name}/Ext/Module.bsl"));
        fs::create_dir_all(module_path.parent().unwrap()).unwrap();
        fs::write(&module_path, body).unwrap();
    }

    /// Write a common module (descriptor XML + `Ext/Module.bsl`) under `base`.
    pub(in crate::state) fn write_common_module_tree(
        base: &std::path::Path,
        name: &str,
        body: &str,
    ) {
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <MetaDataObject xmlns=\"http://v8.1c.ru/8.3/MDClasses\">\n\
         \t<CommonModule uuid=\"00000000-0000-0000-0000-000000000001\">\n\
         \t\t<Properties><Name>{name}</Name><Server>true</Server></Properties>\n\
         \t</CommonModule>\n\
         </MetaDataObject>\n"
        );
        fs::create_dir_all(base.join("CommonModules").join(name).join("Ext")).unwrap();
        fs::write(base.join("CommonModules").join(format!("{name}.xml")), xml).unwrap();
        fs::write(base.join("CommonModules").join(name).join("Ext").join("Module.bsl"), body)
            .unwrap();
    }
}
