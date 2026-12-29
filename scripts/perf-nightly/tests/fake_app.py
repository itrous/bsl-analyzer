"""Scripted stand-in for `bsl-analyzer-app`: `analyze`, `lsp`, `mcp serve`.

Behaviour is chosen by environment variables (the harness strips only `BSL_*` and `EMBEDDING_*`):
  FAKE_LOG     directory for logs (argv, cwd, environment, launch counter)
  FAKE_MODE    comma-separated switches, see below; `<label>=<switch>` only for that binary
Every launch appends `{"argv", "cwd", "env", "cache"}` to FAKE_LOG/launches.jsonl.

Switches:
  cache          create $XDG_CACHE_HOME/bsl-analyzer/workspaces/v1/x and $XDG_CACHE_HOME/keep
  build          create <cwd>/.build/db
  stubborn       spawn a child that ignores SIGTERM and lives on (a daemon)
  daemon         spawn a child that lives on after the client leaves (handles SIGTERM)
  foreign2       on the 2nd measured launch spawn a detached `$FAKE_FOREIGN_PREFIX`x without the run marker
  analyze: no_done, total_mismatch, bad_line, bad_utf8, zero_files, exit2, help_warn, only_first
  helpcheck (BSL_LOG=info): help_noline, help_auto, help_degraded
  lsp: hover_null, never_ready, foreign_publish, noexit, no_pull, help_warn_lsp,
       leak (every didOpen keeps 40 MiB resident for good),
       evict (after a didClose, the first request after the next didOpen is preceded by
              `$/fake/latency` {"id", "seconds": 0.5}: the client's clock moves on by that much),
       global_empty (after a didClose, the next workspace/symbol answers an empty list)
Every LSP didOpen and didClose is appended as `{"method", "uri"}` to FAKE_LOG/documents.jsonl.
  mcp: no_graph, iserror_m1, loading_m6, status_loading_m5, silent_m1,
       never_ready, diag_failed, search_failed, graph_failed, graph_disabled, graph_busy,
       graph_busy_no_target, graph_busy_failure, help_warn_mcp, field_unavailable_m1
  mcp (the release gate):
       graph_answers       `graph resolve` answers `structuredContent.result`: the body with `candidates`
                           (a non-empty list that differs between queries and is cut to `top`), `total`,
                           `total_exact`, `truncated` and `providers`, with `freshness.completeness` beside it
       graph_answers_same  the same list for every query (the gate's control cannot tell answers apart)
       resolve_other       `graph resolve` ids carry a prefix (the answers differ from the other binary's)
       graph_source_not_ready       the `graph` source is `not_ready`: the answer says so and is `partial`
                                    with the reason `index_building`
       graph_source_not_ready_short the same, and the candidate list is one shorter (a difference caused by the gap)
       graph_source_failed          the same with `failed` (the other state of `is_partial()`)
       graph_source_failed_short    the same with `failed` and the shorter list
       graph_no_providers  the body names no sources at all
       graph_freshness_not_a_dict     the body is valid but `freshness` is a string, not an object
       sweep_answers       `diagnostics workspace` answers `structuredContent.aggregates`
       sweep_extra_code    one more aggregate code `X` (for the binary it is set on)
       sweep_other_count   the same codes, one of them counted 8 times instead of 7
       refs_tool           `references` is listed only when the server got `--enable-tool references`
       cand_crash          the server exits right after it answered `initialize`
       daemon_log          the server writes the graph build marks (`done`, `validation`, `published`) of a
                           finished build into the log that `BSL_MCP_DAEMON_LOG` names
       daemon_log_no_validation  the same without the `validation` mark
Every MCP tool call is appended as `{"name", "arguments"}` to FAKE_LOG/tools.jsonl.
"""

import json
import os
import re
import signal
import subprocess
import sys
import tomllib
import urllib.parse

# `<label>=<switch>` applies the switch only to the fake binary with that label.
MODE = {m.split("=", 1)[-1] for m in filter(None, os.environ.get("FAKE_MODE", "").split(","))
        if "=" not in m or m.split("=", 1)[0] == os.environ.get("FAKE_LABEL")}
LOG = os.environ.get("FAKE_LOG")


def measured_launches(log: bytes) -> int:
    """Launches of measured runs; the help check (BSL_LOG=info) does not count.
    A server started at the same moment may be in the middle of its own line,
    cut anywhere, even inside a letter. The log is taken as one read of bytes:
    iterating over the growing file would return the rest of that line as a
    line of its own."""
    return sum(1 for line in log.split(b"\n")[:-1] if "BSL_LOG" not in json.loads(line)["env"])


def launch_number() -> int:
    path = os.path.join(LOG, "launches.jsonl")
    cache = os.environ.get("XDG_CACHE_HOME") or ""
    had = {name: os.path.exists(os.path.join(cache, *name.split("/")))
           for name in ("bsl-analyzer/workspaces/v1/x", "keep")}
    with open(path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({"argv": sys.argv[1:], "cwd": os.getcwd(), "env": dict(os.environ),
                             "cache": cache, "pid": os.getpid(), "had": had,
                             "had_build": os.path.exists(os.path.join(os.getcwd(), ".build"))},
                            ensure_ascii=False) + "\n")
    with open(path, "rb") as fh:
        return measured_launches(fh.read())


def side_effects(number: int) -> None:
    cache = os.environ.get("XDG_CACHE_HOME")
    if "cache" in MODE and cache:
        os.makedirs(os.path.join(cache, "bsl-analyzer", "workspaces", "v1", "x"), exist_ok=True)
        open(os.path.join(cache, "keep"), "a").close()
    if "build" in MODE:
        os.makedirs(os.path.join(os.getcwd(), ".build"), exist_ok=True)
        open(os.path.join(os.getcwd(), ".build", "db"), "a").close()
    if "stubborn" in MODE or "daemon" in MODE:
        ignore = "signal.signal(signal.SIGTERM, signal.SIG_IGN)" if "stubborn" in MODE else "pass"
        child = subprocess.Popen(
            [sys.executable, "-c", f"import signal, sys\n{ignore}\nprint(flush=True)\nwhile True: signal.pause()"],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, start_new_session=True)
        child.stdout.readline()  # the handler is installed before we go on
        with open(os.path.join(LOG, "daemon.pid"), "w") as fh:
            fh.write(str(child.pid))
    if "foreign2" in MODE and number == 2:
        env = {k: v for k, v in os.environ.items() if k != "PERF_NIGHTLY_RUN"}
        child = subprocess.Popen([os.environ["FAKE_FOREIGN_PREFIX"] + "x", "-c", "import signal\nprint(flush=True)\nsignal.pause()"],
                                 executable=sys.executable, env=env, stdin=subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, start_new_session=True)
        child.stdout.readline()
        with open(os.path.join(LOG, "foreign.pid"), "w") as fh:
            fh.write(str(child.pid))


# -- analyze -----------------------------------------------------------------------


def analyze(argv) -> int:
    source = argv[argv.index("--source-dir") + 1]
    if os.environ.get("BSL_LOG") == "info":
        return helpcheck(source)
    if "help_warn" in MODE:
        sys.stderr.write("WARN platform help degraded to the built-in interface facts; descriptions are empty\n")
    if "exit2" in MODE:
        return 2
    files = sorted(os.path.join(dp, f) for dp, _, fs in os.walk(source) for f in fs
                   if f.endswith(".bsl") and "/.git/" not in dp + "/")
    if "only_first" in MODE:
        files = files[:1]
    if "zero_files" in MODE:
        files = []
    out = sys.stdout
    total = len(files) + (1 if "total_mismatch" in MODE else 0)
    out.write(json.dumps({"type": "start", "total_files": total, "version": "fake"}) + "\n")
    if "bad_line" in MODE:
        out.write("{broken\n")
    if "bad_utf8" in MODE:
        out.flush()
        sys.stdout.buffer.write(b'{"type": "file", "path": "\xff"}\n')
        sys.stdout.buffer.flush()
    for path in files:
        out.write(json.dumps({"type": "file", "path": path, "diagnostics": [{"code": "X"}]}) + "\n")
    if "no_done" not in MODE:
        out.write(json.dumps({"type": "done", "elapsed_secs": 0.1, "total_files": total,
                              "total_diagnostics": len(files), "failed_files": 0}) + "\n")
    return 0


def helpcheck(source) -> int:
    with open(os.path.join(source, "bsl-analyzer.toml"), "rb") as fh:
        section = tomllib.load(fh).get("platform_help") or {}
    shown = f"{section.get('source')} ({section['path']})" if section.get("path") else section.get("source")
    if "help_auto" in MODE:
        shown = "auto"
    if "help_noline" not in MODE:
        sys.stderr.write(f"INFO platform_help_bootstrap: platform help loaded source={shown} origin=\"x\"\n")
    if "help_degraded" in MODE:
        sys.stderr.write("WARN platform help degraded to the built-in interface facts; descriptions are empty\n")
    return 0


# -- LSP ----------------------------------------------------------------------------


class Wire:
    def __init__(self):
        self.stdin, self.stdout = sys.stdin.buffer, sys.stdout.buffer

    def read(self):
        headers = {}
        line = self.stdin.readline()
        if not line:
            return None
        while line not in (b"\r\n", b"\n"):
            key, value = line.decode("ascii").split(":", 1)
            headers[key.strip().lower()] = value.strip()
            line = self.stdin.readline()
        return json.loads(self.stdin.read(int(headers["content-length"])))

    def send(self, message):
        body = json.dumps(message, ensure_ascii=False).encode("utf-8")
        self.stdout.write(b"Content-Length: %d\r\n\r\n%s" % (len(body), body))
        self.stdout.flush()

    def reply(self, request, result):
        self.send({"jsonrpc": "2.0", "id": request["id"], "result": result})


LEAK_BYTES = 40 << 20
EVICT_SECONDS = 0.5


def log_document(method, uri):
    with open(os.path.join(LOG, "documents.jsonl"), "a", encoding="utf-8") as fh:
        fh.write(json.dumps({"method": method, "uri": uri}, ensure_ascii=False) + "\n")


LOC = {"uri": "file:///x.bsl", "range": {"start": {"line": 0, "character": 0},
                                         "end": {"line": 0, "character": 1}}}


def lsp() -> int:
    wire = Wire()
    polls = 0
    leaked = []
    closed = slow = empty = False
    if "help_warn_lsp" in MODE:
        sys.stderr.write("WARN platform help unavailable; platform lookups and docs are empty\n")
        sys.stderr.flush()
    while True:
        message = wire.read()
        if message is None:
            return 0
        method = message.get("method")
        if slow and "id" in message:
            slow = False
            wire.send({"jsonrpc": "2.0", "method": "$/fake/latency",
                       "params": {"id": message["id"], "seconds": EVICT_SECONDS}})
        if method == "initialize":
            caps = {} if "no_pull" in MODE else {"diagnosticProvider": {"workspaceDiagnostics": True}}
            wire.reply(message, {"capabilities": caps})
            wire.send({"jsonrpc": "2.0", "method": "$/progress",
                       "params": {"token": "t", "value": {"kind": "end"}}})
        elif method == "workspace/symbol":
            polls += 1
            ready = polls > 2 and "never_ready" not in MODE and not empty
            empty = False
            wire.reply(message, [{"name": "s", "kind": 12, "location": LOC}] if ready else [])
        elif method == "textDocument/didClose":
            log_document(method, message["params"]["textDocument"]["uri"])
            closed = "evict" in MODE
            empty = "global_empty" in MODE
        elif method == "textDocument/didOpen":
            uri = message["params"]["textDocument"]["uri"]
            log_document(method, uri)
            if closed:
                slow, closed = True, False
            if "leak" in MODE:
                # Filled, not zeroed: every page of it is resident.
                leaked.append(b"\x01" * LEAK_BYTES)
            if "foreign_publish" in MODE:
                wire.send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                           "params": {"uri": "file:///elsewhere.bsl", "diagnostics": [{}]}})
                wire.send({"jsonrpc": "2.0", "method": "$/fake/silent", "params": {"uri": uri}})
            else:
                # Lower-case escapes: equal to the client's URI only after decoding.
                encoded = re.sub(r"%[0-9A-F]{2}", lambda m: m.group(0).lower(),
                                 "file://" + urllib.parse.quote(urllib.parse.unquote(uri[len("file://"):])))
                wire.send({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                           "params": {"uri": encoded, "diagnostics": [{"message": "d"}]}})
        elif method == "textDocument/completion":
            wire.reply(message, {"isIncomplete": False, "items": [{"label": "a"}]})
        elif method == "textDocument/hover":
            wire.reply(message, None if "hover_null" in MODE else {"contents": {"kind": "markdown", "value": "h"}})
        elif method in ("textDocument/definition", "textDocument/references"):
            wire.reply(message, [LOC])
        elif method == "textDocument/documentSymbol":
            wire.reply(message, [{"name": "s", "kind": 12, "range": LOC["range"], "selectionRange": LOC["range"]}])
        elif method == "textDocument/inlayHint":
            wire.reply(message, [{"position": {"line": 0, "character": 0}, "label": "h"}])
        elif method == "textDocument/prepareRename":
            wire.reply(message, LOC["range"])
        elif method == "textDocument/rename":
            wire.reply(message, {"changes": {LOC["uri"]: [{"range": LOC["range"], "newText": "n"}]}})
        elif method == "workspace/diagnostic":
            token = message["params"].get("partialResultToken")
            wire.send({"jsonrpc": "2.0", "method": "$/progress", "params": {
                "token": token, "value": {"items": [{"uri": "file:///a.bsl", "kind": "full", "items": []}]}}})
            wire.reply(message, {"items": [{"uri": "file:///b.bsl", "kind": "full", "items": []}]})
        elif method == "shutdown":
            wire.reply(message, None)
        elif method == "exit":
            if "noexit" in MODE:
                continue
            return 0


# -- MCP ----------------------------------------------------------------------------

TOOLS = [
    ("outline", None), ("symbol_info", None), ("diagnostics", ["status", "file"]),
    ("search", ["status", "search_code"]), ("graph", ["status", "overview"]),
    ("metadata", ["info"]), ("syntax_help", None),
]


def text(value, error=False, structured=None):
    result = {"content": [{"type": "text", "text": value}], "isError": error}
    if structured is not None:
        result["structuredContent"] = structured
    return result


GRAPH_STATUS_CALLS = []
SWEEP_AGGREGATES = [
    {"code": "BSL001", "count": 7, "files_affected": 3, "severity": "warning"},
    {"code": "BSL002", "count": 2, "files_affected": 2, "severity": "error"},
]


def resolve_candidates(query, top):
    """Distinct non-empty lists for distinct queries, cut to `top`."""
    key = "same" if "graph_answers_same" in MODE else query
    prefix = "other:" if "resolve_other" in MODE else ""
    candidates = [{"id": f"{prefix}{key}#{i}", "score": 10 - i} for i in range(2 + len(key) % 3)]
    return candidates[:top] if top else candidates


# The sources of `graph resolve`, as the contract names them.
PROVIDERS = [{"provider": name, "state": "answered"}
             for name in ("graph", "metadata_listing", "module_index", "module_members", "platform")]
# A switch that leaves the `graph` source unconsulted, and the state it names.
SOURCE_GAPS = {"graph_source_not_ready": "not_ready", "graph_source_not_ready_short": "not_ready",
               "graph_source_failed": "failed", "graph_source_failed_short": "failed"}


def resolve_answer(candidates):
    """The `graph resolve` body and freshness envelope: the source states and the
    reason code that make a gap visible to the answer criterion."""
    switch = next((name for name in SOURCE_GAPS if name in MODE), None)
    state = SOURCE_GAPS.get(switch, "answered")
    if switch and switch.endswith("_short"):
        candidates = candidates[:-1]
    providers = [{**p, "state": state if p["provider"] == "graph" else p["state"]} for p in PROVIDERS]
    body = {"candidates": candidates, "total": len(candidates), "total_exact": True, "truncated": False,
            "providers": providers}
    if "graph_no_providers" in MODE:
        body.pop("providers")
    partial = state != "answered"
    completeness = {"status": "partial" if partial else "complete",
                    "reasons": [{"code": "index_building",
                                 "detail": f"some name sources could not be consulted (graph: {state})"}]
                               if partial else []}
    if "graph_freshness_not_a_dict" in MODE:
        return body, "building"
    return body, {"completeness": completeness}


def tool_result(name, args, call_index):
    action = args.get("action")
    if name == "diagnostics" and action == "status":
        state = "failed" if "diag_failed" in MODE else "loading" if "never_ready" in MODE else "ready"
        return text(json.dumps({"state": state}), structured={"state": state})
    if name == "search" and action == "status":
        if "search_failed" in MODE:
            return text("Summary:\nlexical: unavailable - search index initialization failed; waiting will not publish it.")
        return text("Summary:\nlexical: reflects the current working tree.")
    if name == "graph" and action == "status":
        target = {"kind": "graph", "reason_code": None, "state": "ready"}
        GRAPH_STATUS_CALLS.append(1)
        if "graph_busy_no_target" in MODE:
            return text(json.dumps({"state": "failed", "error": "graph busy: lease held"}))
        if "graph_busy_failure" in MODE:
            return text(json.dumps({"state": "failed", "error": "graph busy: native failure",
                                    "indexing": {"targets": [{**target, "state": "failed",
                                                              "reason_code": "native_failure"}]}}))
        if "graph_busy" in MODE and len(GRAPH_STATUS_CALLS) <= 2:
            target["state"] = "failed"
            return text(json.dumps({"state": "failed", "error": "graph busy: the cache directory /c is used by "
                                    "another live process (pid 1, version x)", "indexing": {"targets": [target]}}))
        if "graph_failed" in MODE:
            return text(json.dumps({"state": "failed", "error": "builder panicked", "indexing": {"targets": [
                {**target, "state": "failed", "reason_code": "native_failure"}]}}))
        state = "disabled" if "graph_disabled" in MODE else "ready"
        return text(json.dumps({"state": state}))
    if name == "graph" and action == "resolve" and ("graph_answers" in MODE or "graph_answers_same" in MODE):
        body, freshness = resolve_answer(resolve_candidates(args.get("query", ""), args.get("top")))
        return text(json.dumps(body), structured={"result": body, "freshness": freshness})
    if name == "diagnostics" and action == "workspace" and "sweep_answers" in MODE:
        aggregates = [{**a, "count": 8} if "sweep_other_count" in MODE and a["code"] == "BSL001" else a
                      for a in SWEEP_AGGREGATES]
        aggregates += [{"code": "X", "count": 1, "files_affected": 1, "severity": "hint"}] \
            if "sweep_extra_code" in MODE else []
        return text(json.dumps({"aggregates": aggregates}), structured={"aggregates": aggregates})
    if name == "outline" and "field_unavailable_m1" in MODE:
        return text(json.dumps({"nodes": [{"name": "x", "location_unavailable": "no_source_location"}]}))
    if name == "outline" and "iserror_m1" in MODE:
        return text("boom", error=True)
    if name == "metadata" and "loading_m6" in MODE:
        return text(json.dumps({"state": "loading"}))
    if name == "graph" and action == "neighbors" and "neighbors_not_found_text" in MODE:
        return text(json.dumps({"result": {"error": "not_found", "message": "node not found"}}))
    if name == "graph" and action == "neighbors" and "neighbors_not_found" in MODE:
        body = {"error": "not_found", "message": "node not found"}
        return text(json.dumps(body), structured={"result": body})
    if name == "graph" and "status_loading_m5" in MODE:
        return text(json.dumps({"status": "loading"}))
    return text(f"{name} ok")


def silence_once() -> bool:
    try:
        os.close(os.open(os.path.join(LOG, "silenced"), os.O_CREAT | os.O_EXCL))
        return True
    except FileExistsError:
        return False


DAEMON_LOG = (
    "2026-11-08T10:25:46.246818537+03:00  INFO log session started pid=1\n"
    "2026-11-08T10:27:20.000000001+03:00  INFO graph build: index batch 2/71 (first: /x/Module.bsl)\n"
    "2026-11-08T10:27:21.345590215+03:00  INFO graph build: done elapsed_ms=90717\n"
    "2026-11-08T10:28:08.815278827+03:00  INFO graph build: validation elapsed_ms=138186\n"
    "2026-11-08T10:28:13.403670511+03:00  INFO graph build: published elapsed_ms=142775\n")


def write_daemon_log() -> None:
    marks = DAEMON_LOG.splitlines(keepends=True)
    if "daemon_log_no_validation" in MODE:
        marks = [line for line in marks if "validation" not in line]
    with open(os.environ["BSL_MCP_DAEMON_LOG"], "a", encoding="utf-8") as fh:
        fh.writelines(marks)


def mcp(argv) -> int:
    out = sys.stdout
    if MODE & {"daemon_log", "daemon_log_no_validation"}:
        write_daemon_log()
    references = "--enable-tool" in argv and argv[argv.index("--enable-tool") + 1] == "references"
    calls = 0
    if "help_warn_mcp" in MODE:
        sys.stderr.write("WARN platform help degraded to the built-in interface facts; descriptions are empty\n")
        sys.stderr.flush()

    def send(message):
        out.write(json.dumps(message, ensure_ascii=False) + "\n")
        out.flush()

    for line in sys.stdin:
        message = json.loads(line)
        method = message.get("method")
        if "id" not in message:
            continue
        if method == "initialize":
            send({"jsonrpc": "2.0", "id": message["id"], "result": {
                "protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}})
            if "cand_crash" in MODE:
                return 0
        elif method == "tools/list":
            tools = []
            for name, actions in TOOLS + ([("references", None)] if "refs_tool" in MODE and references else []):
                if name == "graph" and "no_graph" in MODE:
                    continue
                props = {"action": {"type": "string", "enum": actions}} if actions else {}
                tools.append({"name": name, "inputSchema": {"type": "object", "properties": props}})
            send({"jsonrpc": "2.0", "id": message["id"], "result": {"tools": tools}})
        elif method == "tools/call":
            calls += 1
            name, args = message["params"]["name"], message["params"].get("arguments") or {}
            with open(os.path.join(LOG, "tools.jsonl"), "a", encoding="utf-8") as fh:
                fh.write(json.dumps({"name": name, "arguments": args}, ensure_ascii=False) + "\n")
            if name == "outline" and "silent_m1" in MODE and silence_once():
                send({"jsonrpc": "2.0", "method": "fake/silent", "params": {"id": message["id"]}})
                continue
            send({"jsonrpc": "2.0", "id": message["id"], "result": tool_result(name, args, calls)})
    return 0


def main() -> int:
    argv = sys.argv[1:]
    side_effects(launch_number())
    if argv[:1] == ["analyze"]:
        return analyze(argv)
    if argv[:1] == ["lsp"]:
        return lsp()
    if argv[:2] == ["mcp", "serve"]:
        return mcp(argv)
    return 64


if __name__ == "__main__":
    sys.exit(main())
