# zed-hadolint

[hadolint](https://github.com/hadolint/hadolint) diagnostics for Dockerfiles in
[Zed](https://zed.dev), published inline as you type.

## Why two crates?

Zed extensions run as WebAssembly and have no API for publishing diagnostics —
the only way an extension can put squiggles in a buffer is by starting a
language server. hadolint, however, is a one-shot CLI: it lints a file, prints
JSON, and exits. It has no LSP mode.

So this repository ships two pieces:

| Path             | What it is                                                                                             |
| ---------------- | ------------------------------------------------------------------------------------------------------ |
| `hadolint-lsp/`  | A small LSP server (stdio) that keeps the open buffer in memory, pipes it to `hadolint -f json --no-fail -`, and publishes the findings as diagnostics. |
| repo root        | The Zed extension: it locates `hadolint-lsp`, launches it for `Dockerfile` buffers, and tells it where `hadolint` lives. |

Because the buffer is fed on stdin, unsaved edits are linted too (debounced by
300 ms while typing, immediate on open and save).

## Requirements

Three things must be in place. The third one is easy to miss and fails
silently — read it before opening an issue.

### 1. hadolint itself

```sh
brew install hadolint
```

Or grab a binary from the [hadolint
releases](https://github.com/hadolint/hadolint/releases). It must be on your
`$PATH`, or you must set `hadolintPath` (see [Configuration](#configuration)).

### 2. The `hadolint-lsp` server

There is no GitHub release pipeline yet, so install it from a clone:

```sh
git clone https://github.com/gregouz/zed-hadolint
cd zed-hadolint
cargo install --path hadolint-lsp
```

This puts `hadolint-lsp` in `~/.cargo/bin`, which must be on your `$PATH` —
or point Zed at the binary explicitly with `lsp.hadolint-lsp.binary.path`.

### 3. The official `Dockerfile` Zed extension — required

**`Dockerfile` is not a built-in Zed language.** This extension declares
`languages = ["Dockerfile"]`, so if no extension provides that language, Zed
has nothing to attach the server to and **nothing happens at all** — no error,
no diagnostics, no log entry.

Install the `Dockerfile` extension from Zed's extension gallery
(`zed: extensions`) before, or right after, installing this one. If you see no
diagnostics on a Dockerfile you know is dirty, check this first.

## Installing the extension

Zed compiles extensions locally, so you need a rustup-managed Rust toolchain —
a Homebrew-installed `rustc` will not work, because Zed needs to be able to add
targets:

```sh
# if you don't already have rustup
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup target add wasm32-wasip2
```

Then, in Zed, run `zed: install dev extension` from the command palette and
select the **repository root** (the directory containing `extension.toml`, not
`hadolint-lsp/`).

Open a Dockerfile and edit in a violation — e.g. `FROM ubuntu:latest` — to
confirm diagnostics appear.

## Configuration

Everything is optional. A fully-specified example for Zed's `settings.json`:

```json
{
  "lsp": {
    "hadolint-lsp": {
      "binary": {
        "path": "/Users/you/.cargo/bin/hadolint-lsp",
        "arguments": [],
        "env": {}
      },
      "initialization_options": {
        "hadolintPath": "/opt/homebrew/bin/hadolint",
        "configPath": ".hadolint.yaml"
      }
    }
  }
}
```

- `binary.path` — where the server binary lives. If unset, the extension looks
  for `hadolint-lsp` on the worktree's `$PATH`. When it cannot find it, Zed
  shows an error with installation instructions.
- `binary.arguments` — extra argv for the server. It takes no arguments today;
  this exists for completeness.
- `binary.env` — extra environment variables. These are **merged over** the
  worktree's shell environment, not substituted for it, so setting one variable
  will not strip `$PATH` out from under the server. Your values win on a key
  collision.
- `initialization_options.hadolintPath` — path to the `hadolint` executable.
  **If you omit it, the extension resolves `hadolint` on the worktree `$PATH`
  and injects it for you** — which is usually more reliable than letting the
  server look it up, since Zed's LSP child process does not necessarily inherit
  your login shell's `$PATH`. Set it explicitly if you keep hadolint somewhere
  unusual. A relative value with no `/` is resolved on `$PATH`; anything
  containing a `/` must exist on disk or the server reports it as missing.
- `initialization_options.configPath` — passed straight through as
  `hadolint -c <value>`. Relative paths resolve against the workspace root.

Note that Zed displays this server as **`hadolint-lsp`** (in the status bar and
in `debug: open language server logs`), which is also the key you use under
`"lsp"`.

## hadolint configuration

The server does not reimplement any of hadolint's configuration — it runs the
real binary, so hadolint's own rules apply:

- **`.hadolint.yaml`** is discovered by hadolint relative to the process working
  directory, which the server sets to the **workspace root**. A
  `.hadolint.yaml` at the root of the folder you opened in Zed will be picked
  up; one sitting next to a Dockerfile in a subdirectory will not. Use
  `configPath` if your config lives elsewhere.
- **Inline pragmas** work as usual, since hadolint parses them itself:

  ```dockerfile
  # hadolint ignore=DL3003
  RUN cd /tmp && make
  ```

- **`ignored:` and `override:`** in `.hadolint.yaml` behave normally:

  ```yaml
  ignored:
    - DL3008
  override:
    error:
      - DL3007
    style:
      - DL3059
  ```

Changing `.hadolint.yaml` takes effect on the next lint of a buffer (edit or
save); the server does not watch the config file.

## Severity mapping

hadolint's level maps onto LSP severities like this:

| hadolint level | LSP severity  | Zed appearance |
| -------------- | ------------- | -------------- |
| `error`        | `Error`       | Error          |
| `warning`      | `Warning`     | Warning        |
| `info`         | `Information` | Info           |
| `style`        | `Hint`        | Hint           |

Any level hadolint might add in future falls back to `Warning` rather than
being dropped.

Each diagnostic carries the rule code (e.g. `DL3007`, `SC2164`) and a
documentation link — the hadolint wiki for `DL*` codes, shellcheck.net for
`SC*` codes.

## Known limitations

- **Diagnostics span the whole line.** hadolint always reports `column: 1` for
  rule violations, so there is no usable column information to narrow the
  range with. The server highlights the entire offending line instead.
- **Large Dockerfiles can feel slow.** Every lint is a fresh `hadolint` process
  over the whole buffer. Typing is debounced by 300 ms, but a multi-hundred-line
  Dockerfile with a lot of shell for shellcheck to chew on will lag behind the
  cursor.
- **No release binaries.** Both halves must be built from source today.
- **Diagnostics only.** No code actions, no quick fixes, no formatting, no
  hover. The server advertises full text sync and nothing else.
- **Config reload is best-effort.** The server handles
  `workspace/didChangeConfiguration` and re-lints every open document when it
  fires, but this has not been verified against Zed's actual payload. If a
  changed `hadolintPath` or `configPath` doesn't take effect, run
  `editor: restart language server`.
- **hadolint missing at startup** produces a single error message and then
  silence — no diagnostics are published, rather than an error per keystroke.

## Development

The two crates are deliberately **independent workspaces** (each has its own
`[workspace]` table and `Cargo.lock`). They target different platforms — the
extension is `wasm32-wasip2`, the server is native — and sharing a workspace
would force one lockfile and one target directory across both.

### Extension (repo root)

```sh
cargo build --release --target wasm32-wasip2
cargo clippy --target wasm32-wasip2 -- -D warnings
```

After changing extension code, use `zed: reload extensions`, or reinstall the
dev extension, to pick it up.

### Server (`hadolint-lsp/`)

```sh
cd hadolint-lsp
cargo test
cargo clippy -- -D warnings
cargo install --path .     # reinstall after changes
```

Then run `editor: restart language server` in Zed so it picks up the new
binary.

`test-fixtures/Dockerfile.bad` is a Dockerfile that trips several rules, useful
for eyeballing the end-to-end result.

To see what the server is actually doing, open `debug: open language server
logs` in Zed and select `hadolint-lsp`.

## License

MIT. See [LICENSE](LICENSE).
