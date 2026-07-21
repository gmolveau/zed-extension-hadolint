//! Invocation, parsing and LSP-mapping of hadolint output.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tower_lsp::lsp_types::{
    CodeDescription, Diagnostic, DiagnosticSeverity, NumberOrString, Position, Range, Url,
};

/// A single finding as emitted by `hadolint -f json`.
///
/// hadolint emits a bare JSON array of these objects; `[]` when clean.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Finding {
    pub code: String,
    pub column: u32,
    pub file: String,
    pub level: String,
    pub line: u32,
    pub message: String,
}

/// Errors that can occur while running hadolint.
#[derive(Debug)]
pub enum HadolintError {
    Spawn(String),
    /// hadolint produced no usable findings and signalled failure, either by
    /// writing to stderr or by exiting nonzero.
    Failed {
        stderr: String,
        stdout: String,
        status: Option<i32>,
    },
    Parse(String),
    /// hadolint did not finish within the allotted time.
    Timeout(Duration),
}

impl std::fmt::Display for HadolintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HadolintError::Spawn(e) => write!(f, "failed to spawn hadolint: {e}"),
            HadolintError::Failed {
                stderr,
                stdout,
                status,
            } => {
                let stderr = stderr.trim();
                let detail = if stderr.is_empty() {
                    format!("no output (stdout: {})", stdout.trim())
                } else {
                    stderr.to_string()
                };
                match status {
                    Some(code) => write!(f, "hadolint failed (exit {code}): {detail}"),
                    None => write!(f, "hadolint failed (killed by signal): {detail}"),
                }
            }
            HadolintError::Parse(e) => write!(f, "could not parse hadolint output: {e}"),
            HadolintError::Timeout(d) => {
                write!(f, "hadolint timed out after {}s", d.as_secs())
            }
        }
    }
}

/// Parse the JSON array printed by `hadolint -f json`.
///
/// The output is not newline-terminated and is a bare array, so trim first.
pub fn parse_findings(stdout: &str) -> Result<Vec<Finding>, HadolintError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(trimmed).map_err(|e| HadolintError::Parse(e.to_string()))
}

/// Locate the hadolint executable: an explicit path if configured, otherwise
/// the first `hadolint` on `PATH`.
///
/// A configured `hadolintPath` is authoritative: if it names a path that does
/// not exist or is not executable we deliberately return `None` rather than
/// silently falling back to whatever `hadolint` happens to be on `PATH`. The
/// caller reports the configured path back to the user, so a typo produces a
/// clear error instead of mysteriously linting with a different binary.
pub fn resolve_binary(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = configured {
        let path = PathBuf::from(p);
        // A configured value may also be a bare command name, which we look up
        // on PATH; that is a lookup, not a fallback.
        if path.is_absolute() || p.contains('/') {
            return if is_executable(&path) { Some(path) } else { None };
        }
        return which(p);
    }
    which("hadolint")
}

fn which(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(cmd))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// How long a single hadolint invocation may take before we give up. Large
/// Dockerfiles have been measured at ~10s, so this is generous but bounded.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(30);

/// Decide what a finished hadolint invocation means.
///
/// Split out from [`run`] so the decision is unit-testable without spawning a
/// process. The important property: an *empty* result is only reported as
/// "clean" when hadolint also said nothing on stderr and exited successfully.
/// hadolint prints `[]` on stdout even when it dies (`-c /nonexistent.yaml`
/// gives exit 1, stdout `[]`, stderr `Uncaught exception`), so stdout alone can
/// never be trusted to mean "no problems".
pub fn interpret_output(
    stdout: &str,
    stderr: &str,
    status: Option<i32>,
) -> Result<Vec<Finding>, HadolintError> {
    let failed = !stderr.trim().is_empty() || status != Some(0);
    match parse_findings(stdout) {
        // Findings came back: hadolint did its job. Warnings on stderr
        // alongside real findings are not fatal.
        Ok(f) if !f.is_empty() => Ok(f),
        Ok(f) => {
            if failed {
                Err(HadolintError::Failed {
                    stderr: stderr.to_string(),
                    stdout: stdout.to_string(),
                    status,
                })
            } else {
                Ok(f)
            }
        }
        Err(e) => {
            if failed {
                Err(HadolintError::Failed {
                    stderr: stderr.to_string(),
                    stdout: stdout.to_string(),
                    status,
                })
            } else {
                Err(e)
            }
        }
    }
}

/// Run hadolint over `text` fed on stdin, returning the parsed findings.
///
/// `cwd` decides which `.hadolint.yaml` hadolint picks up, so it must always be
/// set to a meaningful directory (see `resolve_cwd` in `main.rs`); leaving it
/// unset makes the process inherit the editor's cwd, which is often `/`.
pub async fn run(
    binary: &Path,
    cwd: Option<&Path>,
    config_path: Option<&str>,
    text: &str,
) -> Result<Vec<Finding>, HadolintError> {
    match tokio::time::timeout(RUN_TIMEOUT, run_inner(binary, cwd, config_path, text)).await {
        Ok(r) => r,
        // The future is dropped here; `kill_on_drop` reaps the child process.
        Err(_) => Err(HadolintError::Timeout(RUN_TIMEOUT)),
    }
}

async fn run_inner(
    binary: &Path,
    cwd: Option<&Path>,
    config_path: Option<&str>,
    text: &str,
) -> Result<Vec<Finding>, HadolintError> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.arg("-f").arg("json").arg("--no-fail");
    if let Some(cfg) = config_path {
        cmd.arg("-c").arg(cfg);
    }
    cmd.arg("-");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // If this future is cancelled (timeout, or a newer lint aborting us),
        // do not leave an orphaned hadolint behind.
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| HadolintError::Spawn(e.to_string()))?;

    let mut stdin = child.stdin.take();
    let bytes = text.as_bytes();
    let writer = async {
        if let Some(pipe) = stdin.as_mut() {
            // Ignore write errors: hadolint may close stdin early; the exit
            // status and output are what matter.
            let _ = pipe.write_all(bytes).await;
            let _ = pipe.shutdown().await;
        }
        // Drop the handle so the child sees EOF even on a partial write.
        stdin = None;
    };

    // Write and drain concurrently: writing the whole buffer first would
    // deadlock against a child that fills its stdout pipe before reading EOF.
    let (out, ()) = tokio::join!(child.wait_with_output(), writer);
    let out = out.map_err(|e| HadolintError::Spawn(e.to_string()))?;

    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    interpret_output(&stdout, &stderr, out.status.code())
}

fn severity_for(level: &str) -> DiagnosticSeverity {
    match level {
        "error" => DiagnosticSeverity::ERROR,
        "warning" => DiagnosticSeverity::WARNING,
        "info" => DiagnosticSeverity::INFORMATION,
        "style" => DiagnosticSeverity::HINT,
        // Unknown levels are surfaced rather than dropped.
        _ => DiagnosticSeverity::WARNING,
    }
}

/// Documentation URL for a rule code, or `None` for unrecognised prefixes.
pub fn code_url(code: &str) -> Option<Url> {
    let base = if code.starts_with("DL") {
        "https://github.com/hadolint/hadolint/wiki/"
    } else if code.starts_with("SC") {
        "https://www.shellcheck.net/wiki/"
    } else {
        return None;
    };
    Url::parse(&format!("{base}{code}")).ok()
}

/// Length of `line` in UTF-16 code units, as LSP positions require.
fn utf16_len(line: &str) -> u32 {
    line.chars().map(|c| c.len_utf16() as u32).sum()
}

/// Span the whole line that a finding points at.
///
/// hadolint's `column` is always 1 for rule violations, so it carries no
/// usable information; we highlight the entire line instead. Lines are 1-based;
/// `0` is treated as line 1.
///
/// A line past the end of the buffer is *not* pinned onto the last line — that
/// would manufacture a highlight over unrelated source. We collapse it to a
/// zero-width range at end-of-buffer instead, which the editor shows as a
/// file-level marker.
pub fn line_range(lines: &[&str], line: u32) -> Range {
    if lines.is_empty() {
        return Range::new(Position::new(0, 0), Position::new(0, 0));
    }
    let idx = line.saturating_sub(1);
    if idx as usize >= lines.len() {
        let last = lines.len() as u32 - 1;
        let end = utf16_len(lines[last as usize]);
        return Range::new(Position::new(last, end), Position::new(last, end));
    }
    let end = utf16_len(lines[idx as usize]);
    Range::new(Position::new(idx, 0), Position::new(idx, end))
}

/// Convert a finding into an LSP diagnostic anchored in `lines`.
///
/// Takes pre-split lines so that converting a whole batch stays O(lines +
/// findings) rather than re-splitting the buffer per finding.
pub fn to_diagnostic(finding: &Finding, lines: &[&str]) -> Diagnostic {
    Diagnostic {
        range: line_range(lines, finding.line),
        severity: Some(severity_for(&finding.level)),
        code: Some(NumberOrString::String(finding.code.clone())),
        code_description: code_url(&finding.code).map(|href| CodeDescription { href }),
        source: Some("hadolint".to_string()),
        message: finding.message.clone(),
        related_information: None,
        tags: None,
        data: None,
    }
}

/// Convert every finding for a document.
pub fn to_diagnostics(findings: &[Finding], text: &str) -> Vec<Diagnostic> {
    let lines: Vec<&str> = text.lines().collect();
    findings.iter().map(|f| to_diagnostic(f, &lines)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test helper mirroring the old per-finding entry point.
    fn diag(finding: &Finding, text: &str) -> Diagnostic {
        let lines: Vec<&str> = text.lines().collect();
        to_diagnostic(finding, &lines)
    }

    fn finding(code: &str, level: &str, line: u32) -> Finding {
        Finding {
            code: code.to_string(),
            column: 1,
            file: "-".to_string(),
            level: level.to_string(),
            line,
            message: "some message".to_string(),
        }
    }

    #[test]
    fn parses_empty_array() {
        assert_eq!(parse_findings("[]").unwrap(), Vec::new());
        // hadolint does not newline-terminate its output, but be tolerant.
        assert_eq!(parse_findings("[]\n").unwrap(), Vec::new());
        assert_eq!(parse_findings("").unwrap(), Vec::new());
    }

    #[test]
    fn parses_real_output() {
        let raw = r#"[{"code":"DL3007","column":1,"file":"-","level":"warning","line":1,"message":"Using latest is prone to errors"},{"code":"SC2164","column":1,"file":"-","level":"warning","line":3,"message":"Use cd ... || exit"}]"#;
        let findings = parse_findings(raw).unwrap();
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].code, "DL3007");
        assert_eq!(findings[1].line, 3);
        assert_eq!(findings[1].file, "-");
    }

    #[test]
    fn rejects_non_json() {
        assert!(parse_findings("hadolint: boom").is_err());
    }

    #[test]
    fn severity_mapping() {
        let text = "FROM ubuntu\n";
        let sev = |lvl: &str| {
            diag(&finding("DL3006", lvl, 1), text)
                .severity
                .unwrap()
        };
        assert_eq!(sev("error"), DiagnosticSeverity::ERROR);
        assert_eq!(sev("warning"), DiagnosticSeverity::WARNING);
        assert_eq!(sev("info"), DiagnosticSeverity::INFORMATION);
        assert_eq!(sev("style"), DiagnosticSeverity::HINT);
        assert_eq!(sev("bogus"), DiagnosticSeverity::WARNING);
    }

    #[test]
    fn code_description_dl_vs_sc() {
        let text = "FROM ubuntu\n";
        let dl = diag(&finding("DL3007", "warning", 1), text);
        assert_eq!(
            dl.code_description.unwrap().href.as_str(),
            "https://github.com/hadolint/hadolint/wiki/DL3007"
        );
        let sc = diag(&finding("SC2164", "warning", 1), text);
        assert_eq!(
            sc.code_description.unwrap().href.as_str(),
            "https://www.shellcheck.net/wiki/SC2164"
        );
        let unknown = diag(&finding("XX0001", "warning", 1), text);
        assert!(unknown.code_description.is_none());
    }

    #[test]
    fn code_and_source_are_set() {
        let d = diag(&finding("DL3007", "warning", 1), "FROM ubuntu\n");
        assert_eq!(d.code, Some(NumberOrString::String("DL3007".into())));
        assert_eq!(d.source.as_deref(), Some("hadolint"));
        assert_eq!(d.message, "some message");
    }

    #[test]
    fn whole_line_range_ascii() {
        let text = "FROM ubuntu:latest\nRUN sudo apt-get install foo\n";
        let d = diag(&finding("DL3004", "error", 2), text);
        assert_eq!(d.range.start, Position::new(1, 0));
        assert_eq!(d.range.end, Position::new(1, 28));
    }

    #[test]
    fn whole_line_range_utf16() {
        // "héllo" is 5 UTF-16 units but 6 UTF-8 bytes; the emoji is 2 units.
        let text = "FROM ubuntu\n# héllo 🐳\n";
        let d = diag(&finding("DL3007", "info", 2), text);
        // "# héllo " = 8 units, "🐳" = 2 => 10
        assert_eq!(
            d.range,
            Range::new(Position::new(1, 0), Position::new(1, 10))
        );
    }

    #[test]
    fn line_zero_is_guarded() {
        let text = "FROM ubuntu\nRUN true\n";
        let d = diag(&finding("DL1000", "error", 0), text);
        assert_eq!(
            d.range,
            Range::new(Position::new(0, 0), Position::new(0, 11))
        );
    }

    #[test]
    fn out_of_range_line_collapses_to_end_of_buffer() {
        // Fix 7: an out-of-range line must not manufacture a highlight over the
        // last line; it collapses to a zero-width range at end-of-buffer.
        let text = "FROM ubuntu\nRUN true\n";
        let d = diag(&finding("DL3059", "info", 99), text);
        assert_eq!(
            d.range,
            Range::new(Position::new(1, 8), Position::new(1, 8))
        );
        // The line immediately past the end is already out of range.
        let d = diag(&finding("DL3059", "info", 3), text);
        assert_eq!(
            d.range,
            Range::new(Position::new(1, 8), Position::new(1, 8))
        );
        // The last in-range line still spans normally.
        let d = diag(&finding("DL3059", "info", 2), text);
        assert_eq!(
            d.range,
            Range::new(Position::new(1, 0), Position::new(1, 8))
        );
    }

    #[test]
    fn empty_stdout_with_stderr_is_an_error() {
        // Fix 1: hadolint crashing must never look like a clean file.
        let err = interpret_output("", "hadolint: Uncaught exception", Some(1)).unwrap_err();
        assert!(matches!(err, HadolintError::Failed { .. }), "{err:?}");
        assert!(err.to_string().contains("Uncaught exception"));
    }

    #[test]
    fn empty_array_with_stderr_is_an_error() {
        // The real-world shape: `-c /nonexistent.yaml` => exit 1, stdout "[]",
        // stderr "hadolint: /nonexistent.yaml: openBinaryFile: does not exist".
        let err = interpret_output(
            "[]",
            "hadolint: Uncaught exception: /nonexistent.yaml: does not exist",
            Some(1),
        )
        .unwrap_err();
        assert!(matches!(err, HadolintError::Failed { .. }), "{err:?}");
    }

    #[test]
    fn empty_array_with_nonzero_exit_and_silent_stderr_is_an_error() {
        let err = interpret_output("[]", "", Some(1)).unwrap_err();
        assert!(matches!(err, HadolintError::Failed { .. }), "{err:?}");
        let err = interpret_output("", "", None).unwrap_err();
        assert!(matches!(err, HadolintError::Failed { .. }), "{err:?}");
    }

    #[test]
    fn genuinely_clean_run_is_clean() {
        assert_eq!(interpret_output("[]", "", Some(0)).unwrap(), Vec::new());
        assert_eq!(interpret_output("", "", Some(0)).unwrap(), Vec::new());
    }

    #[test]
    fn findings_survive_noise_on_stderr() {
        let raw = r#"[{"code":"DL3007","column":1,"file":"-","level":"warning","line":1,"message":"m"}]"#;
        // hadolint exits 1 when it has findings even with --no-fail in some
        // versions; real findings must still be published.
        let f = interpret_output(raw, "some warning\n", Some(1)).unwrap();
        assert_eq!(f.len(), 1);
    }

    #[tokio::test]
    async fn bogus_config_surfaces_an_error_not_a_clean_file() {
        // End-to-end against the real binary when it is installed.
        let Some(bin) = resolve_binary(None) else {
            eprintln!("hadolint not installed; skipping");
            return;
        };
        let r = run(
            &bin,
            None,
            Some("/nonexistent-hadolint-config.yaml"),
            "FROM ubuntu:latest\n",
        )
        .await;
        assert!(r.is_err(), "expected an error, got {r:?}");
    }

    #[test]
    fn explicit_path_must_be_executable_and_never_falls_back() {
        // Fix 11: a stale explicit path yields None (a named error upstream),
        // never a silent fallback to the hadolint on PATH.
        assert!(resolve_binary(Some("/nonexistent/hadolint")).is_none());
        // A directory is not executable in the sense we need.
        assert!(resolve_binary(Some("/tmp")).is_none());
        // A real non-executable file is rejected too.
        assert!(resolve_binary(Some("/etc/hosts")).is_none());
    }

    #[test]
    fn empty_buffer_yields_zero_range() {
        let d = diag(&finding("DL1000", "error", 4), "");
        assert_eq!(
            d.range,
            Range::new(Position::new(0, 0), Position::new(0, 0))
        );
    }

    #[test]
    fn to_diagnostics_maps_all() {
        let findings = vec![
            finding("DL3007", "warning", 1),
            finding("SC2164", "style", 2),
        ];
        let ds = to_diagnostics(&findings, "FROM ubuntu:latest\nRUN cd /tmp\n");
        assert_eq!(ds.len(), 2);
        assert_eq!(ds[1].severity, Some(DiagnosticSeverity::HINT));
    }

    #[test]
    fn code_url_prefixes() {
        assert!(code_url("DL3000").is_some());
        assert!(code_url("SC1000").is_some());
        assert!(code_url("").is_none());
    }
}
