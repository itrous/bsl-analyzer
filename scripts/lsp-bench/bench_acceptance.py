#!/usr/bin/env python3
"""Independent startup/references acceptance runs on pinned local corpus copies."""

from __future__ import annotations

import argparse
import json
import math
import os
from pathlib import Path
import platform
import statistics
import sys
import time

from bench_lsp import RssSampler, client_capabilities, sha256_file, workspace_manifest
from lsp_client import LspClient, LspError

STARTUP_METRICS = ("loading_s", "first_diagnostics_s", "diagnostics_vmhwm_kb")


def position_in_text(text, line, column, symbol):
    """Convert a validated one-based Unicode position to LSP UTF-16."""
    lines = text.splitlines()
    if line < 1 or line > len(lines) or column < 1:
        raise ValueError(f"invalid position {line}:{column}")
    source = lines[line - 1]
    if not source[column - 1:].startswith(symbol):
        raise ValueError(f"expected {symbol!r} at {line}:{column}")
    return {"line": line - 1, "character": len(source[:column - 1].encode("utf-16-le")) // 2}


def wait_loading(client, timeout):
    begin = client.wait_notification(
        "$/progress", lambda p: (p.get("value") or {}).get("kind") == "begin"
        and (p.get("value") or {}).get("title") == "Loading", timeout=timeout,
    )
    token = begin["params"]["token"]
    remaining = timeout - (time.monotonic() - begin["received_at"])
    end = client.wait_notification(
        "$/progress", lambda p: p.get("token") == token
        and (p.get("value") or {}).get("kind") == "end", timeout=max(0, remaining),
    )
    if end["received_at"] < begin["received_at"]:
        raise LspError("Loading end preceded its begin")
    return {"token": token, "begin_at": begin["received_at"], "end_at": end["received_at"]}


def open_document(client, uri, text, version, timeout):
    """Accept only the opened revision; unversioned pushes need a unique open."""
    opened_at = time.monotonic()
    client.notify("textDocument/didOpen", {"textDocument": {
        "uri": uri, "languageId": "bsl", "version": version, "text": text,
    }})
    message = client.wait_notification(
        "textDocument/publishDiagnostics", lambda p: p.get("uri") == uri
        and ("version" not in p or p["version"] == version), timeout=timeout,
    )
    if message["received_at"] < opened_at:
        raise LspError("diagnostics preceded didOpen")
    opens = [event for event in client.transcript.events
             if event["dir"] == "out" and event["method"] == "textDocument/didOpen"]
    versioned = "version" in message["params"]
    if not versioned and len(opens) != 1:
        raise LspError("unversioned diagnostics cannot identify more than one open revision")
    return {"opened_at": opened_at, "received_at": message["received_at"],
            "params": message["params"],
            "version_proof": "version" if versioned else "single-didOpen-after-loading"}


def memory_at(pid):
    values = RssSampler._read_status(pid)
    if not all(name in values for name in ("VmRSS", "VmHWM")):
        raise LspError("Linux VmRSS/VmHWM unavailable; process may have exited")
    return {"rss_kb": values["VmRSS"], "vmhwm_kb": values["VmHWM"],
            "sampled_at": time.monotonic()}


def hover_control(client, uri, position, symbol, timeout):
    before = memory_at(client.proc.pid)
    response = client.request("textDocument/hover", {
        "textDocument": {"uri": uri}, "position": position,
    }, timeout=timeout)
    after = memory_at(client.proc.pid)
    result = {"elapsed_s": response.elapsed_s, "result": response.result,
              "error": response.error, "memory_before": before, "memory_after": after}
    if not response.ok or not response.result:
        raise LspError(f"semantic hover control failed: {result}")
    if symbol.casefold() not in json.dumps(response.result, ensure_ascii=False).casefold():
        raise LspError(f"semantic hover does not identify {symbol!r}: {result}")
    return result


def references_request(client, uri, position, include_declaration, timeout):
    before = memory_at(client.proc.pid)
    started = time.monotonic()
    try:
        response = client.request("textDocument/references", {
            "textDocument": {"uri": uri}, "position": position,
            "context": {"includeDeclaration": include_declaration},
        }, timeout=timeout)
        locations = response.result or []
        if not isinstance(locations, list):
            raise LspError("references returned a non-Location result")
        return {"elapsed_s": response.elapsed_s, "locations": locations,
                "error": response.error, "memory_before": before,
                "memory_after": memory_at(client.proc.pid)}
    except LspError as exc:
        return {"elapsed_s": time.monotonic() - started, "locations": [],
                "error": str(exc), "memory_before": before,
                "memory_after": RssSampler._read_status(client.proc.pid)}


def has_control(locations, uri, position):
    point = (position["line"], position["character"])
    for location in locations:
        span = location["range"]
        start = (span["start"]["line"], span["start"]["character"])
        end = (span["end"]["line"], span["end"]["character"])
        if location["uri"] == uri and start <= point < end:
            return True
    return False


def local_locations(locations, workspace):
    """Make result sets comparable across physical copies of one corpus."""
    prefix = Path(workspace).as_uri().rstrip("/") + "/"
    result = []
    for location in locations:
        uri = location["uri"]
        if not uri.startswith(prefix):
            raise LspError(f"reference URI is outside the pinned corpus: {uri}")
        result.append({"path": uri[len(prefix):], "range": location["range"]})
    return sorted(result, key=lambda x: json.dumps(x, sort_keys=True))


def compare_references(baseline, candidate):
    if any(row.get("scenario") != "references" for row in (baseline, candidate)):
        raise ValueError("reference comparison requires two reference runs")
    if baseline["symbol"] != candidate["symbol"] or baseline["compatibility"] != candidate["compatibility"]:
        raise ValueError("reference runs have different symbols or inputs")
    result = {"baseline_preserved": True, "sets_equal": True, "candidate_passed": True,
              "passed": False, "samples": {}, "errors": []}
    for temperature in ("cold", "warm"):
        sets = []
        for label, row in (("baseline", baseline), ("candidate", candidate)):
            sample = next((item for item in row.get("references", [])
                           if item.get("temperature") == temperature), None)
            if label == "candidate":
                result["candidate_passed"] &= bool(sample and sample.get("passed") is True)
            if sample is None:
                error = "missing response"
            elif sample.get("error"):
                error = str(sample["error"])
            elif not isinstance(sample.get("known_locations"), list):
                error = "missing location set"
            else:
                error = None
            if error is not None:
                result["errors"].append(f"{label} {temperature}: {error}")
                sets.append(None)
                continue
            sets.append({json.dumps(item, sort_keys=True, ensure_ascii=False)
                         for item in sample["known_locations"]})
        if any(value is None for value in sets):
            result["baseline_preserved"] = None
            result["sets_equal"] = None
            continue
        removed = sorted(sets[0] - sets[1])
        added = sorted(sets[1] - sets[0])
        result["samples"][temperature] = {
            "baseline_count": len(sets[0]), "candidate_count": len(sets[1]),
            "removed": [json.loads(item) for item in removed],
            "added": [json.loads(item) for item in added],
        }
        if result["baseline_preserved"] is not None:
            result["baseline_preserved"] &= not removed
            result["sets_equal"] &= not removed and not added
    result["candidate_passed"] &= not candidate.get("errors")
    result["passed"] = (result["baseline_preserved"] is True and result["candidate_passed"]
                        and not result["errors"])
    return result


def validate_alternation(baseline, candidate):
    if len(baseline) != len(candidate) or len(baseline) < 3:
        raise ValueError("paired comparison requires at least three measurements per side")
    order = sorted((row["started_at_unix"], label) for label, rows in
                   (("base", baseline), ("candidate", candidate)) for row in rows)
    if [label for _, label in order] != ["base", "candidate"] * len(baseline):
        raise ValueError("startup measurements must alternate base/candidate")
    if len({started for started, _ in order}) != len(order):
        raise ValueError("startup measurements must be separate runs")


def compare_startup(baseline, candidate, *, frozen_metrics=None):
    if len(baseline) < 3 or (candidate and len(candidate) < 3):
        raise ValueError("at least three measurements per side are required")
    compatibility = baseline[0]["compatibility"]
    for row in baseline + candidate:
        if row.get("errors") or row.get("scenario") != "startup":
            raise ValueError("startup series contains an invalid run")
        if row["compatibility"] != compatibility:
            raise ValueError("series differ in corpus, configuration, hardware or cache policy")
    summary = {"baseline_stable": True, "passed": bool(candidate), "metrics": {},
               "compatibility": compatibility}
    for metric in STARTUP_METRICS:
        values = [row["metrics"][metric] for row in baseline]
        if any(not isinstance(value, (int, float)) or not math.isfinite(value) or value <= 0
               for value in values):
            raise ValueError(f"invalid baseline metric {metric}")
        median = statistics.median(values)
        deviation = max(abs(value - median) for value in values)
        tolerance = frozen_metrics[metric]["tolerance"] if frozen_metrics else deviation
        stable = deviation <= .05 * median
        drift_ok = (not frozen_metrics or
                    abs(median - frozen_metrics[metric]["baseline_median"]) <= tolerance)
        result = {"baseline": values, "baseline_median": median, "tolerance": tolerance,
                  "repeat_deviation": deviation, "stable": stable, "drift_ok": drift_ok,
                  "ceiling": median + tolerance}
        if frozen_metrics:
            result["calibration_median_shift"] = median - frozen_metrics[metric]["baseline_median"]
        summary["baseline_stable"] &= stable
        if candidate:
            candidates = [row["metrics"][metric] for row in candidate]
            if any(not isinstance(v, (int, float)) or not math.isfinite(v) or v <= 0
                   for v in candidates):
                raise ValueError(f"invalid candidate metric {metric}")
            candidate_median = statistics.median(candidates)
            result.update(candidate=candidates, candidate_median=candidate_median,
                          passed=stable and candidate_median <= result["ceiling"])
            summary["passed"] &= result["passed"]
        summary["metrics"][metric] = result
    return summary


def hardware():
    details = {"system": platform.system(), "release": platform.release(),
               "machine": platform.machine(), "cpu_count": os.cpu_count(),
               "affinity": sorted(os.sched_getaffinity(0)), "python": platform.python_version()}
    details["cpu"] = next((line.split(":", 1)[1].strip()
                           for line in Path("/proc/cpuinfo").read_text().splitlines()
                           if line.startswith("model name")), "unknown")
    details["memory"] = next(line for line in Path("/proc/meminfo").read_text().splitlines()
                              if line.startswith("MemTotal:"))
    return details


def write_json(path, value):
    Path(path).write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def run_session(args, run):
    workspace = Path(args.workspace).resolve()
    opened = workspace / args.did_open_file
    text = opened.read_bytes().decode("utf-8-sig")
    expected_open_hash = args.expected_document_sha256
    if expected_open_hash and sha256_file(opened) != expected_open_hash:
        raise LspError("didOpen file hash differs from the pinned input")
    run["did_open"] = {"path": args.did_open_file, "sha256": sha256_file(opened), "version": 1}
    env = os.environ.copy()
    cache = Path(args.owned_xdg_root).resolve()
    if cache == workspace or workspace in cache.parents:
        raise LspError("XDG tree must be outside the corpus")
    if args.run_label == "cold" and cache.exists() and any(cache.iterdir()):
        raise LspError("cold run requires an empty owned XDG tree")
    for name, directory in (("XDG_CACHE_HOME", "cache"), ("XDG_STATE_HOME", "state"),
                            ("XDG_DATA_HOME", "data")):
        env[name] = str(cache / directory)
        resolved = Path(env[name]).resolve()
        if resolved == workspace or workspace in resolved.parents:
            raise LspError("each XDG directory must be outside the corpus")
        Path(env[name]).mkdir(parents=True, exist_ok=True)
    run["cache_root"] = str(cache)
    run["compatibility"]["did_open"] = run["did_open"]
    run["compatibility"]["initialization_options"] = args.initialization_options
    with (Path(args.out) / "server-stderr.log").open("wb") as stderr:
        client = LspClient([str(Path(args.binary).resolve()), "lsp", "--mode", "stdio"], cwd=workspace,
                           env=env, default_timeout=args.timeout, stderr=stderr)
        run["pid"] = client.proc.pid
        sampler = RssSampler(client.proc.pid, str(Path(args.out) / "rss.csv"))
        run["rss_clock_monotonic_zero"] = sampler._t0
        try:
            initialize_at = time.monotonic()
            response = client.initialize(workspace.as_uri(), client_capabilities("push"),
                                         timeout=args.boot_timeout,
                                         initialization_options=args.initialization_options)
            run["initialize_result"] = response.result
            if not response.ok:
                raise LspError(f"initialize failed: {response.error}")
            encoding = (response.result or {}).get("capabilities", {}).get("positionEncoding", "utf-16")
            if encoding != "utf-16":
                raise LspError(f"expected UTF-16 positions, server chose {encoding}")
            loading = wait_loading(client, args.boot_timeout)
            run["loading"] = {**loading, "initialize_at": initialize_at,
                              "memory_after": memory_at(client.proc.pid)}
            diagnostic = open_document(client, opened.as_uri(), text, 1, args.timeout)
            diagnostic["memory"] = memory_at(client.proc.pid)
            run["diagnostics"] = diagnostic
            run["metrics"] = {
                "loading_s": loading["end_at"] - initialize_at,
                "loading_span_s": loading["end_at"] - loading["begin_at"],
                "first_diagnostics_s": diagnostic["received_at"] - initialize_at,
                "diagnostics_vmhwm_kb": diagnostic["memory"]["vmhwm_kb"],
            }
            if args.scenario == "startup":
                position = position_in_text(text, args.dependent_line, args.dependent_column,
                                            args.dependent_symbol)
                run["dependent_request"] = {"method": "textDocument/hover", "position": position,
                    "symbol": args.dependent_symbol,
                    **hover_control(client, opened.as_uri(), position, args.dependent_symbol, args.timeout)}
                run["compatibility"]["dependent_request"] = {
                    "position": position, "symbol": args.dependent_symbol}
            else:
                points = []
                opened_anchors = {opened.as_uri()}
                for relative_path, line, column in args.reference_point:
                    path = workspace / relative_path
                    anchor_text = path.read_text(encoding="utf-8-sig")
                    position = position_in_text(anchor_text, int(line), int(column), args.symbol)
                    if path.as_uri() not in opened_anchors:
                        client.notify("textDocument/didOpen", {"textDocument": {
                            "uri": path.as_uri(), "languageId": "bsl",
                            "version": 1, "text": anchor_text,
                        }})
                        opened_anchors.add(path.as_uri())
                    points.append((path.as_uri(), position))
                run["positions"] = [{"uri": uri, "position": pos} for uri, pos in points]
                run["controls"] = [hover_control(client, uri, pos, args.symbol, args.timeout)
                                   for uri, pos in points]
                run["references"] = []
                for temperature in ("cold", "warm"):
                    result = references_request(client, *points[0], args.include_declaration, args.timeout)
                    run["references"].append({"temperature": temperature, **result})
                    result = run["references"][-1]
                    result["control_found"] = has_control(result["locations"], *points[1])
                    result["known_locations"] = local_locations(result["locations"], workspace)
                    result["passed"] = (not result["error"] and result["control_found"]
                        and result["elapsed_s"] < 120
                        and result["memory_after"].get("vmhwm_kb", float("inf")) < 5 * 1024 * 1024)
                    if not result["passed"]:
                        run["errors"].append(f"{temperature} references failed result/time/memory control")
                    if result["error"]:
                        break
            run["memory"] = sampler.stop()
            code = client.shutdown()
            run["exit_code"] = code
            if code != 0:
                run["errors"].append(f"server exit code {code}")
        finally:
            run["memory"] = sampler.stop()
            run["protocol_errors"] = client.protocol_errors
            run["errors"].extend(client.protocol_errors)
            write_json(Path(args.out) / "transcript.json", client.transcript.events)
            write_json(Path(args.out) / "notifications.json", client.notifications_snapshot())
            client.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__, fromfile_prefix_chars="@")
    parser.add_argument("--scenario", choices=("startup", "references"))
    parser.add_argument("--binary")
    parser.add_argument("--workspace")
    parser.add_argument("--release-sha")
    parser.add_argument("--release-parameters", help="exact release build command and flags")
    parser.add_argument("--owned-xdg-root")
    parser.add_argument("--run-label", choices=("cold", "warm"), default="cold")
    parser.add_argument("--cache-policy", help="record page-cache and platform-cache warmup order")
    parser.add_argument("--out", required=True)
    parser.add_argument("--timeout", type=float, default=120)
    parser.add_argument("--boot-timeout", type=float, default=600)
    parser.add_argument("--expected-corpus-sha256")
    parser.add_argument("--did-open-file")
    parser.add_argument("--expected-document-sha256")
    parser.add_argument("--dependent-line", type=int)
    parser.add_argument("--dependent-column", type=int)
    parser.add_argument("--dependent-symbol")
    parser.add_argument("--symbol")
    parser.add_argument("--reference-point", nargs=3, action="append", metavar=("FILE", "LINE", "COLUMN"),
                        help="relative BSL path and one-based position; pass request then control")
    parser.add_argument("--include-declaration", action=argparse.BooleanOptionalAction, default=True)
    parser.add_argument("--initialization-options", type=json.loads, default={})
    parser.add_argument("--baseline", nargs="+", help="startup run.json files; freeze tolerance before candidate")
    parser.add_argument("--candidate", nargs="+", help="startup run.json files to compare")
    parser.add_argument("--paired-baseline", nargs="+", help="new baseline runs alternating with candidate")
    parser.add_argument("--frozen-baseline", help="previous comparison.json frozen before candidate runs")
    parser.add_argument("--reference-baseline", help="reference run.json on the current develop")
    parser.add_argument("--reference-candidate", help="candidate reference run.json for the same symbol")
    args = parser.parse_args()
    output = Path(args.out).resolve()
    if output.exists() and any(output.iterdir()):
        parser.error("--out must be a new or empty directory")
    if args.reference_baseline or args.reference_candidate:
        if not (args.reference_baseline and args.reference_candidate):
            parser.error("both --reference-baseline and --reference-candidate required")
        summary = compare_references(json.loads(Path(args.reference_baseline).read_text()),
                                     json.loads(Path(args.reference_candidate).read_text()))
        output.mkdir(parents=True, exist_ok=True)
        write_json(output / "comparison.json", summary)
        return 0 if summary["passed"] else 1
    if args.baseline:
        baseline = [json.loads(Path(p).read_text()) for p in args.baseline]
        candidates = [json.loads(Path(p).read_text()) for p in args.candidate or []]
        baseline_hashes = [sha256_file(p) for p in args.baseline]
        frozen = None
        if candidates:
            if not args.paired_baseline:
                parser.error("candidate acceptance requires --paired-baseline alternating with candidate")
            if not args.frozen_baseline:
                parser.error("freeze baseline tolerance before candidate runs using --baseline alone")
            frozen = json.loads(Path(args.frozen_baseline).read_text())
            if frozen["baseline_run_hashes"] != baseline_hashes:
                parser.error("baseline runs differ from the frozen tolerance inputs")
            if any(row["started_at_unix"] < frozen["frozen_at_unix"] for row in candidates):
                parser.error("candidate started before baseline tolerance was frozen")
        paired = [json.loads(Path(p).read_text()) for p in args.paired_baseline or []]
        if paired:
            if not candidates or not frozen or not frozen["baseline_stable"]:
                parser.error("paired baseline requires candidates and a stable frozen calibration")
            if any(row["compatibility"] != frozen["compatibility"] for row in paired):
                parser.error("paired baseline inputs differ from frozen calibration")
            if any(row["started_at_unix"] < frozen["frozen_at_unix"] for row in paired):
                parser.error("paired baseline started before tolerance was frozen")
            validate_alternation(paired, candidates)
        summary = compare_startup(paired or baseline, candidates,
                                  frozen_metrics=frozen["metrics"] if paired else None)
        if paired:
            summary["paired_baseline_run_hashes"] = [sha256_file(p) for p in args.paired_baseline]
        summary.update(baseline_run_hashes=baseline_hashes, frozen_at_unix=time.time())
        output.mkdir(parents=True, exist_ok=True)
        write_json(output / "comparison.json", summary)
        return 0 if summary["baseline_stable"] and (not args.candidate or summary["passed"]) else 1
    required = ("scenario", "binary", "workspace", "release_sha", "release_parameters",
                "owned_xdg_root", "cache_policy")
    if any(not getattr(args, name) for name in required):
        parser.error("scenario, binary, workspace, release-sha, release-parameters, owned-xdg-root, cache-policy required")
    if not (args.did_open_file and args.expected_corpus_sha256 and args.expected_document_sha256):
        parser.error("pin --did-open-file, --expected-document-sha256 and --expected-corpus-sha256")
    if args.scenario == "references" and (not args.symbol or len(args.reference_point or []) != 2):
        parser.error("references requires --symbol and two --reference-point arguments")
    if args.scenario == "startup" and not (args.dependent_symbol and args.dependent_line and args.dependent_column):
        parser.error("startup requires --dependent-symbol, --dependent-line and --dependent-column")
    if args.timeout <= 0 or args.boot_timeout <= 0:
        parser.error("timeouts must be positive")
    workspace = Path(args.workspace).resolve()
    for name in [args.did_open_file, *(point[0] for point in args.reference_point or [])]:
        path = Path(name)
        if path.is_absolute() or not (workspace / path).resolve().is_relative_to(workspace):
            parser.error("document and reference paths must be relative to and inside the corpus")
    if output == workspace or workspace in output.parents:
        parser.error("--out must be outside the corpus")
    output.mkdir(parents=True, exist_ok=True)
    run = {"scenario": args.scenario, "release_sha": args.release_sha,
           "release_parameters": args.release_parameters, "run_label": args.run_label,
           "symbol": args.symbol, "started_at_unix": time.time(), "argv": sys.argv,
           "binary_sha256": sha256_file(args.binary), "errors": [], "metrics": {},
           "controller_sha256": sha256_file(__file__),
           "client_sha256": sha256_file(Path(__file__).with_name("lsp_client.py"))}
    manifest = workspace_manifest(workspace, corpus=True)
    write_json(output / "input-manifest.json", manifest)
    config = workspace / "bsl-analyzer.toml"
    run["compatibility"] = {"corpus_sha256": manifest["sha256"], "hardware": hardware(),
        "controller_sha256": run["controller_sha256"], "client_sha256": run["client_sha256"],
        "release_parameters": args.release_parameters,
        "cache_policy": args.cache_policy, "run_label": args.run_label,
        "config_sha256": sha256_file(config) if config.exists() else None,
        "environment": {key: os.environ.get(key) for key in
            ("RAYON_NUM_THREADS", "TOKIO_WORKER_THREADS", "BSL_LOG", "BSL_PROFILE", "RUSTFLAGS",
             "BSL_BATCH_WORKERS", "BSL_BATCH_CHUNK", "BSL_BATCH_MEM_BUDGET_MB", "BSL_LSP_WORKERS")},
        "include_declaration": args.include_declaration, "symbol": args.symbol,
        "did_open_file": args.did_open_file, "reference_points": args.reference_point}
    run["input_file_count"] = len(manifest["files"])
    run["input_bytes"] = sum(entry["bytes"] for entry in manifest["files"])
    try:
        if manifest["sha256"] != args.expected_corpus_sha256:
            raise LspError("corpus hash differs; pin a new snapshot and remeasure baseline first")
        run_session(args, run)
    except (LspError, OSError, ValueError) as exc:
        run["errors"].append(str(exc))
    finally:
        after = workspace_manifest(workspace, corpus=True)
        run["workspace_unchanged"] = after["sha256"] == manifest["sha256"]
        if not run["workspace_unchanged"]:
            run["errors"].append("corpus changed during measurement")
        write_json(output / "run.json", run)
    print(json.dumps({"metrics": run["metrics"], "errors": run["errors"]}, ensure_ascii=False))
    return 1 if run["errors"] else 0


if __name__ == "__main__":
    sys.exit(main())
