use std::collections::HashMap;

use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Result};

/// The id under which this language server is registered in `extension.toml`,
/// and therefore the key users write under `"lsp"` in their Zed settings.
const SERVER_ID: &str = "hadolint-lsp";

/// Name of the server binary we look for on `$PATH`.
const SERVER_BIN: &str = "hadolint-lsp";

/// Name of the hadolint binary the server shells out to.
const HADOLINT_BIN: &str = "hadolint";

struct HadolintExtension;

impl HadolintExtension {
    /// Resolve the `hadolint-lsp` binary.
    ///
    /// Precedence:
    /// 1. `lsp.hadolint-lsp.binary.path` from the user's Zed settings.
    /// 2. `hadolint-lsp` found on the worktree's `$PATH`.
    fn server_binary(worktree: &zed::Worktree) -> Option<String> {
        let configured = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.binary)
            .and_then(|binary| binary.path);

        configured.or_else(|| worktree.which(SERVER_BIN))
    }

    /// Overlay the user's `binary.env` on top of the worktree shell
    /// environment.
    ///
    /// Entries keep the shell's order; a user entry with the same key replaces
    /// the shell value in place, and keys the shell does not have are appended
    /// (sorted, so the result is deterministic). Never replaces the shell
    /// environment wholesale: the server locates `hadolint` via `$PATH`, so
    /// losing it would silently disable all diagnostics.
    fn merge_env(
        shell_env: Vec<(String, String)>,
        mut user_env: HashMap<String, String>,
    ) -> Vec<(String, String)> {
        let mut seen: Vec<String> = Vec::new();
        let mut merged: Vec<(String, String)> = Vec::new();
        for (key, value) in shell_env {
            // A key repeated in the shell environment is kept only once,
            // otherwise a later duplicate could shadow the user's override.
            if seen.contains(&key) {
                continue;
            }
            let value = user_env.get(&key).cloned().unwrap_or(value);
            seen.push(key.clone());
            merged.push((key, value));
        }
        user_env.retain(|key, _| !seen.contains(key));

        let mut extra: Vec<(String, String)> = user_env.into_iter().collect();
        extra.sort();
        merged.extend(extra);
        merged
    }

    fn not_found_error() -> String {
        format!(
            "Could not find the `{SERVER_BIN}` binary.\n\
             \n\
             Install it from a clone of the extension repository:\n\
             \n\
             \x20   git clone https://github.com/gregouz/zed-hadolint\n\
             \x20   cd zed-hadolint\n\
             \x20   cargo install --path hadolint-lsp\n\
             \n\
             This installs `{SERVER_BIN}` into `~/.cargo/bin`, which must be on your `$PATH`.\n\
             \n\
             Alternatively, point Zed at an existing binary by adding this to your Zed\n\
             settings.json (replace the path with the absolute path to your binary):\n\
             \n\
             \x20   \"lsp\": {{\n\
             \x20     \"{SERVER_ID}\": {{\n\
             \x20       \"binary\": {{\n\
             \x20         \"path\": \"/absolute/path/to/{SERVER_BIN}\"\n\
             \x20       }}\n\
             \x20     }}\n\
             \x20   }}\n\
             \n\
             Note that `{SERVER_BIN}` also requires the `{HADOLINT_BIN}` binary itself\n\
             (https://github.com/hadolint/hadolint) to be installed."
        )
    }
}

impl zed::Extension for HadolintExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let path = Self::server_binary(worktree).ok_or_else(Self::not_found_error)?;

        let binary_settings = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.binary);

        let args = binary_settings
            .as_ref()
            .and_then(|binary| binary.arguments.clone())
            .unwrap_or_default();

        let user_env = binary_settings
            .as_ref()
            .and_then(|binary| binary.env.clone())
            .unwrap_or_default();

        // Merge the user's `binary.env` *over* the worktree's shell environment
        // rather than replacing it. The server resolves `hadolint` through
        // `$PATH`, so dropping the shell env — which setting even a single
        // variable used to do — silently broke hadolint discovery.
        let env = Self::merge_env(worktree.shell_env(), user_env);

        Ok(zed::Command {
            command: path,
            args,
            env,
        })
    }

    fn language_server_initialization_options(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let user_options = LspSettings::for_worktree(SERVER_ID, worktree)
            .ok()
            .and_then(|settings| settings.initialization_options);

        // Forward the user's `initialization_options` verbatim, only filling in
        // `hadolintPath` when they did not set it themselves. Zed's LSP child
        // process may not inherit the same `$PATH` as the user's shell, so
        // resolving it here is more reliable than letting the server do it.
        let mut options = match user_options {
            Some(serde_json::Value::Object(map)) => map,
            // A non-object value is not something we can meaningfully merge
            // into; pass it through untouched.
            Some(other) => return Ok(Some(other)),
            None => serde_json::Map::new(),
        };

        if !options.contains_key("hadolintPath") {
            if let Some(hadolint) = worktree.which(HADOLINT_BIN) {
                options.insert("hadolintPath".to_string(), hadolint.into());
            }
        }

        if options.is_empty() {
            return Ok(None);
        }

        Ok(Some(serde_json::Value::Object(options)))
    }
}

zed::register_extension!(HadolintExtension);
