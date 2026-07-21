//! A minimal LSP server that surfaces `hadolint` diagnostics for Dockerfiles.
//!
//! Transport is stdio. The server keeps the current buffer text in memory and
//! feeds it to `hadolint -f json --no-fail -` on stdin, so unsaved edits are
//! linted too.

mod hadolint;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tower_lsp::jsonrpc::Result as LspResult;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server};

const DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Debug, Default, Clone)]
struct Config {
    hadolint_path: Option<String>,
    config_path: Option<String>,
}

impl Config {
    fn from_options(value: &serde_json::Value) -> Self {
        let get = |key: &str| {
            value
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .filter(|s| !s.is_empty())
        };
        Config {
            hadolint_path: get("hadolintPath"),
            config_path: get("configPath"),
        }
    }
}

#[derive(Default)]
struct State {
    /// Current in-memory text of every open document.
    documents: HashMap<Url, String>,
    /// Last version number the editor reported for each document, published
    /// back with the diagnostics so the editor can discard stale batches.
    versions: HashMap<Url, i32>,
    /// Per-document generation counter. Bumped by *every* event that makes the
    /// buffer stale (open, change, save, configuration change) so an in-flight
    /// lint can tell that its result has been superseded.
    generations: HashMap<Url, Arc<AtomicU64>>,
    /// The task currently linting each document, so a newer lint can abort it.
    pending: HashMap<Url, tokio::task::AbortHandle>,
    /// All workspace folders, not just the first (multi-root workspaces).
    workspace_roots: Vec<PathBuf>,
    config: Config,
    /// Resolved hadolint executable, or `None` when it could not be found.
    binary: Option<PathBuf>,
    /// The last error surfaced to the user, so we report each distinct failure
    /// once instead of once per keystroke.
    last_error: Option<String>,
}

/// Condense an error for a popup: hadolint's crashes carry a multi-line Haskell
/// backtrace which is useless in a toast. The full text still goes to the log.
fn summarize(message: &str) -> String {
    let head: String = message
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    if head.chars().count() > 200 {
        let truncated: String = head.chars().take(200).collect();
        format!("{truncated}… (see the language server log for the full error)")
    } else {
        head
    }
}

/// Directory to run hadolint in, which decides which `.hadolint.yaml` applies.
///
/// Prefers the workspace folder that actually contains the document (multi-root
/// workspaces have more than one, and `folders.first()` is arbitrary), falls
/// back to the document's own parent directory when it lives outside every
/// folder or when there are no folders at all (a single-file open). Returning
/// `None` here would make hadolint inherit the editor's cwd, which is often `/`.
fn resolve_cwd(roots: &[PathBuf], uri: &Url) -> Option<PathBuf> {
    let doc = uri.to_file_path().ok();
    if let Some(doc) = doc.as_deref() {
        // Longest matching root wins, so nested folders beat their parents.
        let best = roots
            .iter()
            .filter(|r| doc.starts_with(r))
            .max_by_key(|r| r.components().count());
        if let Some(root) = best {
            return Some(root.clone());
        }
        if let Some(parent) = doc.parent() {
            return Some(parent.to_path_buf());
        }
    }
    // Non-file URI (untitled buffers): fall back to a workspace folder.
    roots.first().cloned()
}

struct Backend {
    client: Client,
    state: Arc<Mutex<State>>,
}

impl Backend {
    fn new(client: Client) -> Self {
        Backend {
            client,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Whether `generation` is still the newest one for `uri`.
    async fn is_current(state: &Mutex<State>, uri: &Url, generation: u64) -> bool {
        let s = state.lock().await;
        match s.generations.get(uri) {
            Some(c) => c.load(Ordering::SeqCst) == generation,
            // The document was closed.
            None => false,
        }
    }

    /// Report a failure to the user, at most once per distinct message.
    ///
    /// `log_message` goes to a log pane nobody opens, so the first occurrence of
    /// each distinct error is raised with `show_message`; repeats (one per
    /// keystroke, potentially) are only logged.
    async fn report_error(&self, message: String) {
        let is_new = {
            let mut state = self.state.lock().await;
            if state.last_error.as_deref() == Some(message.as_str()) {
                false
            } else {
                state.last_error = Some(message.clone());
                true
            }
        };
        if is_new {
            self.client
                .show_message(MessageType::ERROR, summarize(&message))
                .await;
        }
        self.client.log_message(MessageType::ERROR, message).await;
    }

    /// Tell the user, once, when the configured hadolint cannot be used.
    async fn report_missing_binary(&self, config: &Config) {
        if self.state.lock().await.binary.is_some() {
            return;
        }
        // A configured `hadolintPath` never falls back to PATH, so name the
        // exact path that failed rather than blaming "hadolint" generically.
        let detail = match config.hadolint_path.as_deref() {
            Some(p) => format!(
                "the configured `hadolintPath` ({p}) does not exist or is not executable \
                 (it is used as-is; there is no fallback to PATH)"
            ),
            None => "could not find a `hadolint` executable on PATH".to_string(),
        };
        self.report_error(format!(
            "hadolint-lsp: {detail}. Install hadolint or fix the `hadolintPath` \
             initialization option. No diagnostics will be published."
        ))
        .await;
    }

    /// Lint `uri` using the current in-memory text and publish the result.
    ///
    /// `generation` is the debounce token this lint was started with; if a newer
    /// event bumped the counter while hadolint was running (it can take seconds
    /// on a large Dockerfile) the result is stale and is dropped rather than
    /// clobbering whatever the newer lint publishes.
    async fn lint(&self, uri: Url, generation: u64) {
        let (text, version, binary, cwd, config_path) = {
            let state = self.state.lock().await;
            let Some(text) = state.documents.get(&uri).cloned() else {
                return;
            };
            // Degrade gracefully: without a binary we simply publish nothing.
            // The missing binary was already reported at initialize time.
            let Some(binary) = state.binary.clone() else {
                return;
            };
            (
                text,
                state.versions.get(&uri).copied(),
                binary,
                resolve_cwd(&state.workspace_roots, &uri),
                state.config.config_path.clone(),
            )
        };

        let result = hadolint::run(&binary, cwd.as_deref(), config_path.as_deref(), &text).await;

        if !Self::is_current(&self.state, &uri, generation).await {
            return;
        }

        match result {
            Ok(findings) => {
                // The `file` field of a finding is `-` (or `/dev/stdin` for
                // parse errors) because we lint via stdin; the URI we publish
                // under is always the document's own.
                let diagnostics = hadolint::to_diagnostics(&findings, &text);
                self.client
                    .publish_diagnostics(uri, diagnostics, version)
                    .await;
            }
            Err(e) => {
                // Never leave stale diagnostics pinned in the editor: an errored
                // lint knows nothing, so it publishes nothing.
                self.client
                    .publish_diagnostics(uri, Vec::new(), version)
                    .await;
                self.report_error(format!("hadolint-lsp: {e}")).await;
            }
        }
    }

    /// Invalidate any in-flight lint for `uri` and return the new generation.
    async fn bump(&self, uri: &Url) -> u64 {
        let mut state = self.state.lock().await;
        let counter = state
            .generations
            .entry(uri.clone())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone();
        counter.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Schedule a lint after `delay`; a newer event supersedes and aborts it.
    ///
    /// Always spawns, so notification handlers return immediately instead of
    /// blocking the whole server for the duration of a lint.
    async fn schedule_lint(&self, uri: Url, delay: Duration) {
        let generation = self.bump(&uri).await;

        let client = self.client.clone();
        let state = self.state.clone();
        let task_uri = uri.clone();
        let handle = tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
                if !Backend::is_current(&state, &task_uri, generation).await {
                    return;
                }
            }
            let backend = Backend { client, state };
            backend.lint(task_uri, generation).await;
        });

        // Abort the previous lint for this document so we never have more than
        // one hadolint process in flight per file.
        let mut state = self.state.lock().await;
        if let Some(previous) = state.pending.insert(uri, handle.abort_handle()) {
            previous.abort();
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> LspResult<InitializeResult> {
        let config = params
            .initialization_options
            .as_ref()
            .map(Config::from_options)
            .unwrap_or_default();

        // Keep every folder: which one applies is decided per document.
        let mut roots: Vec<PathBuf> = params
            .workspace_folders
            .as_ref()
            .map(|folders| {
                folders
                    .iter()
                    .filter_map(|f| f.uri.to_file_path().ok())
                    .collect()
            })
            .unwrap_or_default();
        if roots.is_empty() {
            #[allow(deprecated)]
            if let Some(root) = params.root_uri.as_ref().and_then(|u| u.to_file_path().ok()) {
                roots.push(root);
            }
        }

        let binary = hadolint::resolve_binary(config.hadolint_path.as_deref());

        {
            let mut state = self.state.lock().await;
            state.workspace_roots = roots;
            state.binary = binary.clone();
            state.config = config.clone();
        }

        self.report_missing_binary(&config).await;

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "hadolint-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                ..ServerCapabilities::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "hadolint-lsp initialized")
            .await;
    }

    async fn shutdown(&self) -> LspResult<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        {
            let mut state = self.state.lock().await;
            state
                .documents
                .insert(uri.clone(), params.text_document.text);
            state
                .versions
                .insert(uri.clone(), params.text_document.version);
        }
        // Spawned like every other lint, so this handler returns immediately.
        self.schedule_lint(uri, Duration::ZERO).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        // Sync kind is FULL, so the last change carries the whole buffer.
        let Some(change) = params.content_changes.into_iter().next_back() else {
            return;
        };
        {
            let mut state = self.state.lock().await;
            state.documents.insert(uri.clone(), change.text);
            state
                .versions
                .insert(uri.clone(), params.text_document.version);
        }
        self.schedule_lint(uri, DEBOUNCE).await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        if let Some(text) = params.text {
            let mut state = self.state.lock().await;
            state.documents.insert(uri.clone(), text);
        }
        self.schedule_lint(uri, Duration::ZERO).await;
    }

    /// Pick up edits to `lsp.hadolint-lsp.initialization_options` without a
    /// server restart. Editors that push settings send the same shape we get in
    /// `initialization_options`; some nest it under the server name.
    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        let settings = params
            .settings
            .get("hadolint-lsp")
            .or_else(|| params.settings.get("hadolint"))
            .unwrap_or(&params.settings);
        if !settings.is_object() {
            return;
        }
        let config = Config::from_options(settings);
        let binary = hadolint::resolve_binary(config.hadolint_path.as_deref());

        let uris: Vec<Url> = {
            let mut state = self.state.lock().await;
            state.config = config.clone();
            state.binary = binary;
            // A new configuration may well fix (or change) the failure, so allow
            // the next error to be surfaced again.
            state.last_error = None;
            state.documents.keys().cloned().collect()
        };

        self.report_missing_binary(&config).await;
        for uri in uris {
            self.schedule_lint(uri, Duration::ZERO).await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        {
            let mut state = self.state.lock().await;
            state.documents.remove(&uri);
            state.versions.remove(&uri);
            // Removing the generation makes any in-flight lint drop its result.
            state.generations.remove(&uri);
            if let Some(pending) = state.pending.remove(&uri) {
                pending.abort();
            }
        }
        // Clear anything the editor is still showing for this document.
        self.client.publish_diagnostics(uri, Vec::new(), None).await;
    }
}

#[tokio::main]
async fn main() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let (service, socket) = LspService::new(Backend::new);
    Server::new(stdin, stdout, socket).serve(service).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_reads_camel_case_keys() {
        let v = serde_json::json!({
            "hadolintPath": "/usr/local/bin/hadolint",
            "configPath": ".hadolint.yaml"
        });
        let c = Config::from_options(&v);
        assert_eq!(c.hadolint_path.as_deref(), Some("/usr/local/bin/hadolint"));
        assert_eq!(c.config_path.as_deref(), Some(".hadolint.yaml"));
    }

    #[test]
    fn config_defaults_when_absent_or_empty() {
        let c = Config::from_options(&serde_json::json!({}));
        assert!(c.hadolint_path.is_none() && c.config_path.is_none());
        let c = Config::from_options(&serde_json::json!({"hadolintPath": ""}));
        assert!(c.hadolint_path.is_none());
    }

    #[test]
    fn summarize_trims_multiline_backtraces() {
        let long = format!("hadolint failed: {}\nline two\nline three", "x".repeat(300));
        let s = summarize(&long);
        assert!(s.chars().count() < 260, "{s}");
        assert!(!s.contains("line three"));
        assert_eq!(summarize("short one"), "short one");
    }

    fn uri(p: &str) -> Url {
        Url::from_file_path(p).unwrap()
    }

    #[test]
    fn cwd_falls_back_to_document_parent_without_workspace() {
        // Fix 4: a single-file open must not inherit the editor's cwd.
        let cwd = resolve_cwd(&[], &uri("/home/me/project/Dockerfile")).unwrap();
        assert_eq!(cwd, PathBuf::from("/home/me/project"));
    }

    #[test]
    fn cwd_uses_the_workspace_folder_containing_the_document() {
        let roots = vec![PathBuf::from("/a/one"), PathBuf::from("/a/two")];
        // Fix 17: not just `folders.first()`.
        let cwd = resolve_cwd(&roots, &uri("/a/two/sub/Dockerfile")).unwrap();
        assert_eq!(cwd, PathBuf::from("/a/two"));
    }

    #[test]
    fn cwd_prefers_the_most_specific_workspace_folder() {
        let roots = vec![PathBuf::from("/a"), PathBuf::from("/a/nested")];
        let cwd = resolve_cwd(&roots, &uri("/a/nested/Dockerfile")).unwrap();
        assert_eq!(cwd, PathBuf::from("/a/nested"));
    }

    #[test]
    fn cwd_falls_back_to_parent_for_documents_outside_every_folder() {
        let roots = vec![PathBuf::from("/a/one")];
        let cwd = resolve_cwd(&roots, &uri("/elsewhere/Dockerfile")).unwrap();
        assert_eq!(cwd, PathBuf::from("/elsewhere"));
    }

    #[test]
    fn cwd_for_non_file_uri_uses_a_workspace_folder() {
        let roots = vec![PathBuf::from("/a/one")];
        let u = Url::parse("untitled:Untitled-1").unwrap();
        assert_eq!(resolve_cwd(&roots, &u), Some(PathBuf::from("/a/one")));
        assert_eq!(resolve_cwd(&[], &u), None);
    }
}
