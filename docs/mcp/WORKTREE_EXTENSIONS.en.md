# Use a different extension in an editor or MCP session

[Русский](WORKTREE_EXTENSIONS.md)

Two clients can open the same project with different directories for one declared extension. Its name, scope and dependencies stay the same. One backend owns the main configuration and its index. The override session sees its saved changes. The editor alone sees the contents of its unsaved buffers.

## Install one local build

Use a binary with worktree support, the **1C bsl-analyzer** (`ElishevKirill.bsl-analyzer-lsp` 0.1.14) VS Code extension, Python 3.9+ and the local source tree for the same version. The source distribution contains the example and its MCP client. The commands below use Bash. On Windows, use the corresponding `.exe`, absolute paths and `py -3` for `python3`.

To try a local build before publication, install the release executable in a separate user directory. Run the following commands in the source root. Skip the first line if you already have the release build.

```bash
cargo build --locked --release --bin bsl-analyzer-app
ANALYZER_HOME="$HOME/.local/bsl-worktree-demo"
mkdir -p "$ANALYZER_HOME/bin"
install -m 755 "${CARGO_TARGET_DIR:-target}/release/bsl-analyzer-app" "$ANALYZER_HOME/bin/bsl-analyzer-app"
APP="$ANALYZER_HOME/bin/bsl-analyzer-app"
"$APP" --version
"$APP" mcp serve --help
"$APP" lsp --help
"$APP" cache prune --help
```

For an existing installation, set `APP` to its absolute executable path. MCP help should list `--worktree-extension` and `--worktree-vector-budget`, LSP help should list `--worktree-extension`, and prune help should list `--dir` and `--execute`. To install the editor extension from a local VSIX, use **Extensions → … → Install from VSIX…** and select the BSL Analyzer LSP package. The editor will use the same `APP` path. [Installation and build](../../README.md#установка)

## Prepare the sample

Prepare a copy of the example and its environment from the source root.

```bash
DEMO="$HOME/bsl-worktree-demo"
python3 examples/worktree_session.py prepare "$DEMO"
export BSL_CACHE_DIR="$DEMO-cache"
unset EMBEDDING_URL EMBEDDING_MODEL EMBEDDING_PROVIDER EMBEDDING_API_KEY
unset BSL_SEARCH_BASELINE_CONFIG BSL_WORKTREE_EXTENSIONS
```

The sample uses a local database. To run without an external provider, apply the `unset` in both shells. If your usual VS Code instance inherits provider settings, start a separate instance from the same environment.

Choose a new directory for `DEMO`. The command copies the bundled synthetic project so you can edit it. Its `bsl-analyzer.toml` declares the main configuration in `base`, the provider extension `Поставщик` in `extensions/provider-a`, and its dependent consumer `Потребитель`. The alternative provider is in `extensions/provider-b`. Set the same `DEMO`, `APP` and `BSL_CACHE_DIR` in a second terminal. Leave both connections open for the comparison.

## Open two MCP sessions

Open two terminals in the source root. Run one of the following commands in each terminal.

```bash
python3 examples/worktree_session.py connect "$DEMO" --binary "$APP"
```

```bash
python3 examples/worktree_session.py connect "$DEMO" --binary "$APP" \
  --worktree-extension 'Поставщик=extensions/provider-b'
```

The client opens a local stdio connection. Enter one command per line to see each tool response. In another MCP client, set the executable to `APP`, pass `BSL_CACHE_DIR` in the environment, and use the argument list below. For the main session, omit the last two elements. For the override session, keep all elements. Substitute the absolute path to the prepared project.

```json
["mcp", "serve", "--profile", "workspace", "--mode", "broker",
 "--source-dir", "/absolute/path/to/bsl-worktree-demo",
 "--worktree-extension", "Поставщик=extensions/provider-b"]
```

| Example command | What to look for |
|---|---|
| `symbol ДатьСтроку` | In the main session, `symbol_info` returns the definition in `extensions/provider-a` and type `Строка`. The override has no definition for this call. |
| `symbol ДатьЧисло` | The override returns a definition in `extensions/provider-b` and type `Число`. The main session has no definition for this call. |
| `diag` | Both sessions report `UnresolvedBareCall` for `НетТакойПроцедуры` in the consumer module. |
| `search ДатьЧисло` | In the override, look for a hit with this exact `symbol` and `origin: "session"`. The shared consumer also contains the call text. |
| `status` | Once ready, the override shows counts of documents, embedded documents, requests and bytes in `worktree_vectors`. Ordinary sessions omit this field. |

If a tool reports `worktree_loading`, repeat the command once the server is ready. To check the call graph in the override session, enter `resolve ДатьЧисло` and copy `result.candidates[0].address.graph_id` without quotes. Substitute it for `ID` in `source ID` and `callers ID`. The first response shows the function in `provider-b`, the second shows a call from `УдвоитьРезультат`. The graph covers verified declarations and calls between changed modules. Coverage of links to other modules is partial. Request a fresh ID after editing or reconnecting.

The ordinary `--extension` sets the entire initial list of extensions. Use `--worktree-extension` to preserve the scopes and dependencies from TOML. To override several extensions, repeat `--worktree-extension NAME=PATH`. Relative paths are resolved from the project root. Each name must identify one declared extension. Overlaps with an active root, cache or another override produce an error. For MCP, select the `workspace` profile and `broker` mode. The `broker-required` mode requires a running process with the specified PID. Standalone, HTTP and the `reference` profile do not support overrides. If admission fails, correct the reported problem and reconnect.

## Open the example in VS Code

For an isolated profile, run the following command in the terminal with `DEMO` set. If you have the prebuilt extension in unpacked form, set `BSL_EXTENSION` to the directory containing `package.json` and `dist/extension.js`. For a VSIX, skip the symbolic link and use **Install from VSIX…** in the empty window.

```bash
mkdir -p "$DEMO-code/extensions"
ln -s "$BSL_EXTENSION" "$DEMO-code/extensions/elishevkirill.bsl-analyzer-lsp-0.1.14"
code --new-window --user-data-dir "$DEMO-code/data" --extensions-dir "$DEMO-code/extensions"
```

1. In the empty window, choose **Preferences: Open User Settings (JSON)** from the command palette. Set `bsl-analyzer-lsp.server.path` to the absolute path of `APP`. In `bsl-analyzer-lsp.server.extraEnv`, set only `BSL_CACHE_DIR` to the same absolute value used in both terminals. Use the JSON in step 3 with the override line and the preceding comma removed. Save before opening any BSL file to prevent a server download. Choose **File → Open Folder…** and select `DEMO`. If prompted, trust the folder you created for this example.
2. Open `extensions/consumer/CommonModules/Потребитель/Ext/Module.bsl`. Press **F12** on the name in `Общий.ДатьСтроку()`. The editor opens the module in `provider-a`. There is no definition for `ДатьЧисло` yet.
3. Add the override to the same settings, save and run **Developer: Reload Window**. Substitute both absolute paths. The value of `BSL_WORKTREE_EXTENSIONS` is a string containing a JSON array.

   ```json
   {
     "bsl-analyzer-lsp.server.path": "/absolute/path/to/bsl-analyzer-app",
     "bsl-analyzer-lsp.server.extraEnv": {
       "BSL_CACHE_DIR": "/absolute/path/to/bsl-worktree-demo-cache",
       "BSL_WORKTREE_EXTENSIONS": "[\"Поставщик=extensions/provider-b\"]"
     }
   }
   ```

4. In the consumer, press **F12** on `ДатьЧисло`. The target is now `extensions/provider-b/CommonModules/Общий/Ext/Module.bsl`. There is no longer a definition for `ДатьСтроку`. VS Code starts LSP in auto mode. For another LSP client, launch `"$APP" lsp --mode auto --worktree-extension 'Поставщик=extensions/provider-b'` and open `DEMO` as the workspace folder. Supply LSP overrides through either arguments or the environment variable.
5. Turn off **File → Auto Save** for this check. Copy the following method to the end of the open provider module.

   ```bsl
   Процедура ТолькоПослеСохранения() Экспорт
   КонецПроцедуры
   ```

   While the tab shows an unsaved change, **Go to Symbol in Editor…** shows the method. Enter `search ТолькоПослеСохранения` in both MCP clients. Neither has that exact symbol yet. Save, wait for the update, then repeat the search. Only the override session returns that exact symbol with `origin: "session"`. Remove the sample method and save.
6. Remove `BSL_WORKTREE_EXTENSIONS` from the settings, reload the window and press **F12** on `ДатьСтроку` again. The target returns to `provider-a`. Enter `quit` to close an MCP session. A new connection without the override argument uses the main composition.

## Coverage, cost and recovery

Exact search on saved text and the local call graph are available without embedding the changed modules. A hit with `origin: "shared"` comes from a verified shared file. A hit with `origin: "session"` comes from the override. Check `coverage.status` and `coverage.reason` even if there are no hits. For example, `partial` can mean that the shared index could not be verified for this generation or that vectors are unavailable. An empty partial result cannot establish that the symbol is absent.

The optional MCP argument `--worktree-vector-budget 2:32768` permits up to two document requests and a total of 32768 bytes of UTF-8 JSON request bodies for that connection. Choose two positive integers based on your provider’s pricing. Background requests send prepared fragments of the changed modules to the configured provider. Enable this only where sending those sources to that provider is authorized. Each attempt consumes budget before sending, including failed attempts and retries. Saving a file preserves the amount already spent. The existing query embedding is accounted for separately from document requests. To return to local text search for changed modules, reconnect without that option. For a fully offline run, use a project with no remote database or external embedding provider.

If you receive `worktree_resource_exhausted`, close unused sessions and reconnect. If the main composition changes, its owner disappears, or an extension directory moves, verify the paths and reconnect. Check the state of any interrupted operation before trying it again. Exact search and the local call graph remain available after a provider failure or when the vector budget runs out. See `worktree_vectors` for the counters and reason.

## Preview cache cleanup

View the inventory and plan in a terminal with the same `BSL_CACHE_DIR`.

```bash
"$APP" cache list --cache-dir "$BSL_CACHE_DIR"
"$APP" cache prune --cache-dir "$BSL_CACHE_DIR"
```

`list` shows each directory name, workspace, size and owner lease. `prune` prints a plan with the reason for each decision. Add `--dir NAME_FROM_LIST` to preview a specific directory. A live lease and a directory younger than ten minutes are protected even when named. Switching the override on or off preserves existing directories. By default a cache for an existing workspace is retained. Explicitly deleting it after release requires indexing again on the next launch. The preview is sufficient for this walkthrough. Actual removal requires the separate `--execute` argument.
