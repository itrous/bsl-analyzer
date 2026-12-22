"""Explore the bundled extension example through a local MCP stdio connection."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "crates/bsl-analyzer/tests/fixtures/shared_workspace_analysis_s6"
CONSUMER = Path("extensions/consumer/CommonModules/Потребитель/Ext/Module.bsl")
COMMANDS = "Enter symbol NAME, diag, search TEXT, resolve NAME, source ID, callers ID, status or quit."
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "scripts/perf-nightly"))
from clock import RealClock
from mcp_client import McpClient


def tool_input(command, argument, project):
    if command == "symbol" and argument:
        path = project / CONSUMER
        for line, source in enumerate(path.read_text(encoding="utf-8-sig").splitlines()):
            offset = source.find("Общий." + argument + "(")
            if offset >= 0:
                column = len(source[:offset + len("Общий.")].encode("utf-16-le")) // 2
                return "symbol_info", {"path": str(path), "line": line, "column": column}
        raise ValueError("The consumer has no call to Общий." + argument)
    if command == "diag" and not argument:
        return "diagnostics", {"action": "file", "path": str(project / CONSUMER),
                               "codes": ["UnresolvedBareCall"], "min_severity": "hint"}
    if command == "search" and argument:
        return "search", {"action": "search_code", "query": argument, "limit": 5}
    if command == "resolve" and argument:
        return "graph", {"action": "resolve", "query": argument}
    if command == "source" and argument:
        return "graph", {"action": "source", "ids": [argument]}
    if command == "callers" and argument:
        return "graph", {"action": "callers", "id": argument, "call_sites": True}
    if command == "status" and not argument:
        return "search", {"action": "status"}
    raise ValueError(COMMANDS)


def connect(args, project):
    command = [args.binary, "mcp", "serve", "--profile", "workspace", "--mode", "broker",
               "--source-dir", str(project)]
    for binding in args.worktree_extension:
        command.extend(["--worktree-extension", binding])
    if args.worktree_vector_budget is not None:
        command.extend(["--worktree-vector-budget", args.worktree_vector_budget])
    if not (project / CONSUMER).is_file():
        raise ValueError("Use the example directory created by prepare.")
    client = McpClient(command, str(project), os.environ.copy(), None, RealClock())
    failed = False
    try:
        _, result, error = client.initialize(90)
        if error or not result:
            raise ValueError(f"MCP initialize failed ({error}). See server stderr above.")
        print(COMMANDS, flush=True)
        for line in sys.stdin:
            command_name, _, argument = line.strip().partition(" ")
            if not command_name:
                continue
            if command_name == "quit":
                break
            try:
                tool, arguments = tool_input(command_name, argument.strip(), project)
            except ValueError as exc:
                failed = True
                print(exc, file=sys.stderr)
                continue
            _, result, error = client.call_tool(tool, arguments, 90)
            if error == "closed":
                raise ValueError("The server disconnected. Start a new connection.")
            if error or not isinstance(result, dict) or result.get("isError"):
                if not error or not error.endswith(": worktree_loading"):
                    failed = True
                response = {"error": error or result or "empty MCP response"}
            else:
                response = result
            if "structuredContent" in response:
                response = response["structuredContent"]
            print(json.dumps(response, ensure_ascii=False, indent=2), flush=True)
    finally:
        client.close_stdin()
        try:
            client.proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            client.proc.terminate()
            client.proc.wait(timeout=15)
        client.release()
    return int(failed or client.proc.returncode != 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    prepare = actions.add_parser("prepare", help="copy the example to a new directory")
    prepare.add_argument("project", type=Path)
    start = actions.add_parser("connect", help="open a stdio session with the installed analyzer")
    start.add_argument("project", type=Path)
    start.add_argument("--binary", default="bsl-analyzer", help="installed executable name or absolute path")
    start.add_argument("--worktree-extension", action="append", default=[], metavar="NAME=PATH")
    start.add_argument("--worktree-vector-budget", metavar="REQUESTS:BYTES")
    args = parser.parse_args()
    project = args.project.expanduser().resolve()
    if args.action == "prepare":
        if project.is_relative_to(FIXTURE.resolve()):
            parser.error("Choose a destination outside the bundled example.")
        shutil.copytree(FIXTURE, project)
        print(project)
    else:
        return connect(args, project)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
        sys.exit(str(exc))
