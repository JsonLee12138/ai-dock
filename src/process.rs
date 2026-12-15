//! Tri-platform process resolution, Windows `.cmd` npm shim unwrapping,
//! `CVE-2024-24576` arg compaction, and cancellable timeout subprocess runner.

use std::ffi::OsString;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::cancel::CancelToken;
use crate::error::AiError;

/// Leave generous headroom below `cmd.exe`'s 8,191-character command-line cap
/// after adding `cmd.exe /d /c`, the script path, flags, and quoting.
pub const WINDOWS_BATCH_MAX_ARG_CHARS: usize = 5_500;
/// Default maximum combined bytes captured per stdout/stderr pipe before a
/// runaway child process is terminated.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_NPM_SHIM_BYTES: usize = 32_768;

/// Host operating system discriminant for Factory + Adapter dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    MacOs,
    Linux,
    Windows,
}

impl HostOs {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

/// Captured environment variables and extra search directories for executable
/// discovery and subprocess preparation.
#[derive(Clone, Debug)]
pub struct ProcessEnv {
    pub os: HostOs,
    pub home: Option<PathBuf>,
    pub path: OsString,
    pub local_app_data: Option<PathBuf>,
    pub app_data: Option<PathBuf>,
    pub extra_dirs: Vec<PathBuf>,
    pub use_login_shell_fallback: bool,
}

impl ProcessEnv {
    pub fn current() -> Self {
        Self {
            os: HostOs::current(),
            home: std::env::home_dir(),
            path: std::env::var_os("PATH").unwrap_or_default(),
            local_app_data: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            app_data: std::env::var_os("APPDATA").map(PathBuf::from),
            extra_dirs: Vec::new(),
            use_login_shell_fallback: cfg!(unix),
        }
    }

    pub fn with_extra_dirs(mut self, extra_dirs: Vec<PathBuf>) -> Self {
        self.extra_dirs = extra_dirs;
        self
    }

    /// Resolves a bare executable name or direct path (including `~/`
    /// expansion) using enriched search directories and platform extensions.
    pub fn resolve_executable(&self, command_or_name: &str) -> Option<PathBuf> {
        let adapter = ProcessAdapterFactory::create_for(self.os);
        let trimmed = command_or_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let exts = adapter.executable_extensions();

        if let Some(expanded) = self.expand_tilde(trimmed) {
            let s = expanded.to_string_lossy();
            return resolve_in_dir(None, &s, exts);
        }

        let path = Path::new(trimmed);
        if path.is_absolute()
            || path.components().count() > 1
            || trimmed.contains('/')
            || trimmed.contains('\\')
        {
            return resolve_in_dir(None, trimmed, exts);
        }

        for dir in self.search_dirs(&*adapter) {
            if let Some(found) = resolve_in_dir(Some(&dir), trimmed, exts) {
                return Some(found);
            }
        }

        if self.use_login_shell_fallback && self.os == HostOs::current() {
            for dir in login_shell_path_dirs() {
                if let Some(found) = resolve_in_dir(Some(dir), trimmed, exts) {
                    return Some(found);
                }
            }
        }
        None
    }

    /// Builds an enriched `PATH` string that also prepends the parent
    /// directories of `programs` (so `#!/usr/bin/env node` resolves sibling
    /// binaries in nvm/volta/fnm directories).
    pub fn enriched_path_var_for(&self, programs: &[&Path]) -> OsString {
        let adapter = ProcessAdapterFactory::create_for(self.os);
        let mut dirs = Vec::new();
        for prog in programs {
            if let Some(parent) = prog.parent()
                && !parent.as_os_str().is_empty()
            {
                let p = parent.to_path_buf();
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
        for dir in self.search_dirs(&*adapter) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        if self.use_login_shell_fallback
            && self.os == HostOs::current()
            && (self.has_minimal_system_path()
                || is_login_shell_cache_populated())
        {
            for dir in login_shell_path_dirs() {
                if !dirs.contains(dir) {
                    dirs.push(dir.clone());
                }
            }
        }
        std::env::join_paths(dirs).unwrap_or_else(|_| self.path.clone())
    }

    fn expand_tilde(&self, raw: &str) -> Option<PathBuf> {
        let home = self.home.as_ref()?;
        if raw == "~" {
            return Some(home.clone());
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return Some(home.join(rest));
        }
        if self.os == HostOs::Windows
            && let Some(rest) = raw.strip_prefix("~\\")
        {
            return Some(home.join(rest));
        }
        None
    }

    fn has_minimal_system_path(&self) -> bool {
        if self.os == HostOs::Windows {
            return false;
        }
        let entries: Vec<PathBuf> = std::env::split_paths(&self.path)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        entries.is_empty()
            || entries.iter().all(|p| {
                matches!(
                    p.to_str(),
                    Some("/usr/bin" | "/bin" | "/usr/sbin" | "/sbin")
                )
            })
    }

    fn search_dirs(
        &self,
        adapter: &dyn ProcessPlatformAdapter,
    ) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        for dir in &self.extra_dirs {
            if !dir.as_os_str().is_empty() && !dirs.contains(dir) {
                dirs.push(dir.clone());
            }
        }
        for dir in adapter.candidate_bin_dirs(self) {
            if dir.is_dir() && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        if self.os == HostOs::current() {
            for entry in std::env::split_paths(&self.path) {
                if !entry.as_os_str().is_empty() && !dirs.contains(&entry) {
                    dirs.push(entry);
                }
            }
        } else {
            let sep = adapter.path_separator();
            let path_str = self.path.to_string_lossy();
            for part in path_str.split(sep) {
                let trimmed = part.trim();
                if !trimmed.is_empty() {
                    let entry = PathBuf::from(trimmed);
                    if !dirs.contains(&entry) {
                        dirs.push(entry);
                    }
                }
            }
        }
        dirs
    }
}

/// Prepared subprocess program and argument list after OS-specific batch/shim
/// normalization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedInvocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub prefer_stdin_for_large_batch: bool,
}

/// Platform-specific executable discovery and batch-script adapter.
pub trait ProcessPlatformAdapter: Send + Sync {
    fn candidate_bin_dirs(&self, env: &ProcessEnv) -> Vec<PathBuf>;
    fn executable_extensions(&self) -> &'static [&'static str];
    fn path_separator(&self) -> char;
    fn prepare_batch_invocation(
        &self,
        program: &Path,
        args: &[String],
        env: &ProcessEnv,
    ) -> PreparedInvocation;
}

fn push_unix_toolchain_dirs(dirs: &mut Vec<PathBuf>, home: &Path) {
    for rel in [
        ".local/bin",
        ".cargo/bin",
        ".bun/bin",
        ".npm-global/bin",
        ".volta/bin",
        ".asdf/shims",
        ".mise/shims",
        ".local/share/pnpm",
        "bin",
    ] {
        let mut p = home.to_path_buf();
        for seg in rel.split('/') {
            p.push(seg);
        }
        dirs.push(p);
    }
}

/// Stateless macOS process adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct MacOsProcessAdapter;

impl ProcessPlatformAdapter for MacOsProcessAdapter {
    fn candidate_bin_dirs(&self, env: &ProcessEnv) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(ref home) = env.home {
            push_unix_toolchain_dirs(&mut dirs, home);
            dirs.push(home.join("Library").join("pnpm"));
        }
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from(
            "/Applications/Antigravity.app/Contents/Resources/app/bin",
        ));
        dirs
    }

    fn executable_extensions(&self) -> &'static [&'static str] {
        &[""]
    }

    fn path_separator(&self) -> char {
        ':'
    }

    fn prepare_batch_invocation(
        &self,
        program: &Path,
        args: &[String],
        _env: &ProcessEnv,
    ) -> PreparedInvocation {
        PreparedInvocation {
            program: program.to_path_buf(),
            args: args.to_vec(),
            prefer_stdin_for_large_batch: false,
        }
    }
}

/// Stateless Linux process adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxProcessAdapter;

impl ProcessPlatformAdapter for LinuxProcessAdapter {
    fn candidate_bin_dirs(&self, env: &ProcessEnv) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(ref home) = env.home {
            push_unix_toolchain_dirs(&mut dirs, home);
        }
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/bin"));
        dirs.push(PathBuf::from("/home/linuxbrew/.linuxbrew/bin"));
        dirs
    }

    fn executable_extensions(&self) -> &'static [&'static str] {
        &[""]
    }

    fn path_separator(&self) -> char {
        ':'
    }

    fn prepare_batch_invocation(
        &self,
        program: &Path,
        args: &[String],
        _env: &ProcessEnv,
    ) -> PreparedInvocation {
        PreparedInvocation {
            program: program.to_path_buf(),
            args: args.to_vec(),
            prefer_stdin_for_large_batch: false,
        }
    }
}

/// Stateless Windows process adapter (`.exe`/`.cmd`/`.bat`, npm shim
/// unwrapping, `CVE-2024-24576` newline stripping, and 5,500-char compaction).
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsProcessAdapter;

impl ProcessPlatformAdapter for WindowsProcessAdapter {
    fn candidate_bin_dirs(&self, env: &ProcessEnv) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(ref home) = env.home {
            dirs.push(home.join(".local").join("bin"));
            dirs.push(home.join(".cargo").join("bin"));
            dirs.push(home.join(".bun").join("bin"));
            dirs.push(home.join(".volta").join("bin"));
            dirs.push(home.join(".mise").join("shims"));
        }
        if let Some(ref local) = env.local_app_data
            && !local.as_os_str().is_empty()
        {
            dirs.push(local.join("Programs").join("antigravity").join("bin"));
            dirs.push(local.join("pnpm"));
            dirs.push(local.join("Programs"));
        }
        if let Some(ref app_data) = env.app_data
            && !app_data.as_os_str().is_empty()
        {
            dirs.push(app_data.join("npm"));
        }
        dirs
    }

    fn executable_extensions(&self) -> &'static [&'static str] {
        &["", "exe", "cmd", "bat"]
    }

    fn path_separator(&self) -> char {
        ';'
    }

    fn prepare_batch_invocation(
        &self,
        program: &Path,
        args: &[String],
        env: &ProcessEnv,
    ) -> PreparedInvocation {
        if !is_windows_batch_script(program) {
            return PreparedInvocation {
                program: program.to_path_buf(),
                args: args.to_vec(),
                prefer_stdin_for_large_batch: false,
            };
        }

        if let Some((node_exe, js_script)) = unwrap_npm_cmd_shim(program, env) {
            let mut node_args = Vec::with_capacity(args.len() + 1);
            node_args.push(js_script.to_string_lossy().into_owned());
            node_args.extend(args.iter().cloned());
            return PreparedInvocation {
                program: node_exe,
                args: node_args,
                prefer_stdin_for_large_batch: false,
            };
        }

        let mut prefer_stdin = false;
        let sanitized_args = args
            .iter()
            .map(|arg| {
                let cleaned = sanitize_windows_batch_arg(arg);
                if cleaned.chars().count() > WINDOWS_BATCH_MAX_ARG_CHARS {
                    prefer_stdin = true;
                }
                compact_windows_batch_arg(&cleaned, WINDOWS_BATCH_MAX_ARG_CHARS)
            })
            .collect();

        PreparedInvocation {
            program: program.to_path_buf(),
            args: sanitized_args,
            prefer_stdin_for_large_batch: prefer_stdin,
        }
    }
}

/// Factory returning the [`ProcessPlatformAdapter`] for a given [`HostOs`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessAdapterFactory;

impl ProcessAdapterFactory {
    pub fn create_for(os: HostOs) -> Box<dyn ProcessPlatformAdapter> {
        match os {
            HostOs::MacOs => Box::new(MacOsProcessAdapter),
            HostOs::Linux => Box::new(LinuxProcessAdapter),
            HostOs::Windows => Box::new(WindowsProcessAdapter),
        }
    }
}

/// Returns `true` if `path` exists as a regular file and (on Unix) has an
/// executable permission bit set.
#[cfg_attr(
    not(feature = "cli"),
    allow(
        dead_code,
        reason = "used by CliRuntime when cli feature is enabled"
    )
)]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(unix)]
fn login_shell_cache() -> &'static std::sync::OnceLock<Vec<PathBuf>> {
    static CACHE: std::sync::OnceLock<Vec<PathBuf>> =
        std::sync::OnceLock::new();
    &CACHE
}

#[cfg(unix)]
fn is_login_shell_cache_populated() -> bool {
    login_shell_cache().get().is_some()
}

#[cfg(not(unix))]
const fn is_login_shell_cache_populated() -> bool {
    false
}

#[cfg(unix)]
fn login_shell_path_dirs() -> &'static [PathBuf] {
    login_shell_cache()
        .get_or_init(probe_unix_login_shell_path)
        .as_slice()
}

#[cfg(not(unix))]
const fn login_shell_path_dirs() -> &'static [PathBuf] {
    &[]
}

#[cfg(unix)]
fn extract_sentinel_path_output(raw: &str) -> Option<&str> {
    const START: &str = "__AI_DOCK_PATH_START__";
    const END: &str = "__AI_DOCK_PATH_END__";
    let (_, after_start) = raw.rsplit_once(START)?;
    let (between, _) = after_start.split_once(END)?;
    Some(between)
}

#[cfg(unix)]
fn probe_unix_login_shell_path() -> Vec<PathBuf> {
    let default_shell = if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/bin/sh"
    };
    let shell_env = std::env::var("SHELL").ok();
    let shell = shell_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && Path::new(s).is_file())
        .unwrap_or(default_shell);

    let is_fish = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("fish"));

    let mut cmd = Command::new(shell);
    if is_fish {
        cmd.args([
            "-l",
            "-c",
            "printf '__AI_DOCK_PATH_START__%s__AI_DOCK_PATH_END__' (string join ':' $PATH)",
        ]);
    } else {
        cmd.args([
            "-lc",
            "printf '__AI_DOCK_PATH_START__%s__AI_DOCK_PATH_END__' \"$PATH\"",
        ]);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return Vec::new();
    };
    let stdout = child.stdout.take();
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout {
            let _ = pipe.take(65_536).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(reader_handle);
                    return Vec::new();
                }
                std::thread::sleep(
                    deadline
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20)),
                );
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(reader_handle);
                return Vec::new();
            }
        }
    }

    let bytes = reader_handle.join().unwrap_or_default();
    let raw = String::from_utf8_lossy(&bytes);
    let Some(path_str) = extract_sentinel_path_output(&raw) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    for entry in std::env::split_paths(path_str) {
        if !entry.as_os_str().is_empty() && !dirs.contains(&entry) {
            dirs.push(entry);
        }
    }
    dirs
}

fn resolve_in_dir(
    base_dir: Option<&Path>,
    name: &str,
    exts: &[&str],
) -> Option<PathBuf> {
    for ext in exts {
        let file_name = if ext.is_empty() {
            name.to_owned()
        } else {
            format!("{name}.{ext}")
        };
        let cand = match base_dir {
            Some(dir) => dir.join(&file_name),
            None => PathBuf::from(&file_name),
        };
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn is_windows_batch_script(program: &Path) -> bool {
    program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
        })
}

pub fn sanitize_windows_batch_arg(arg: &str) -> String {
    arg.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

pub fn compact_windows_batch_arg(arg: &str, max_chars: usize) -> String {
    const SEPARATOR: &str =
        " ... (trimmed for Windows batch command limit) ... ";

    let sanitized = sanitize_windows_batch_arg(arg);
    let total_chars = sanitized.chars().count();
    if total_chars <= max_chars {
        return sanitized;
    }

    let sep_chars = SEPARATOR.chars().count();
    let Some(available) = max_chars.checked_sub(sep_chars) else {
        return sanitized.chars().take(max_chars).collect();
    };
    if available < 16 {
        return sanitized.chars().take(max_chars).collect();
    }

    let tail_budget = available / 4;
    let head_budget = available.saturating_sub(tail_budget);
    let head: String = sanitized.chars().take(head_budget).collect();
    let tail: String = sanitized
        .chars()
        .skip(total_chars.saturating_sub(tail_budget))
        .collect();
    format!("{head}{SEPARATOR}{tail}")
}

fn extract_npm_shim_script_path(
    content: &str,
    shim_dir: &Path,
) -> Option<PathBuf> {
    const PREFIXES: [&str; 4] = ["%~dp0\\", "%dp0%\\", "%~dp0/", "%dp0%/"];
    let lower = content.to_ascii_lowercase();
    let mut cursor = 0;

    while cursor < lower.len() {
        let rest = &lower[cursor..];
        let next = PREFIXES
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|pos| (pos, *prefix)))
            .min_by_key(|(pos, _)| *pos);
        let Some((rel_pos, prefix)) = next else {
            break;
        };
        let match_start = cursor + rel_pos;
        let path_start = match_start + prefix.len();
        cursor = path_start;

        let quoted =
            match_start > 0 && content.as_bytes()[match_start - 1] == b'"';
        let tail = &content[path_start..];
        let path_len = if quoted {
            let Some(end_quote) = tail.find('"') else {
                continue;
            };
            if tail[..end_quote].contains(['\r', '\n']) {
                continue;
            }
            end_quote
        } else {
            tail.find(|c: char| {
                c.is_ascii_whitespace() || matches!(c, '"' | '&' | '|' | ')')
            })
            .unwrap_or(tail.len())
        };

        let rel_path = &tail[..path_len];
        if rel_path.ends_with(['\\', '/']) {
            continue;
        }

        let mut candidate = shim_dir.to_path_buf();
        let mut has_segment = false;
        let mut rejected = false;
        for seg in rel_path.split(['\\', '/']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if seg == ".." {
                rejected = true;
                break;
            }
            candidate.push(seg);
            has_segment = true;
        }

        let is_js = candidate
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("js")
                    || ext.eq_ignore_ascii_case("cjs")
                    || ext.eq_ignore_ascii_case("mjs")
            });
        if !rejected && has_segment && is_js && candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

fn unwrap_npm_cmd_shim(
    program: &Path,
    env: &ProcessEnv,
) -> Option<(PathBuf, PathBuf)> {
    let file = fs::File::open(program).ok()?;
    let meta = file.metadata().ok()?;
    if meta.len() > MAX_NPM_SHIM_BYTES as u64 {
        return None;
    }

    let mut buf =
        Vec::with_capacity((meta.len() as usize).min(MAX_NPM_SHIM_BYTES));
    file.take((MAX_NPM_SHIM_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_NPM_SHIM_BYTES {
        return None;
    }

    let content = String::from_utf8(buf).ok()?;
    let shim_dir = program.parent()?;
    let js_path = extract_npm_shim_script_path(&content, shim_dir)?;
    let exts = WindowsProcessAdapter.executable_extensions();
    let node_exe = resolve_in_dir(Some(shim_dir), "node", exts)
        .or_else(|| env.resolve_executable("node"))?;
    Some((node_exe, js_path))
}

/// Parameters for executing a single subprocess command.
#[derive(Clone, Debug)]
pub struct CommandRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    pub stdin_data: Option<Vec<u8>>,
    pub timeout: Duration,
    pub cancel: Option<CancelToken>,
    pub env_context: Option<ProcessEnv>,
    pub max_output_bytes: Option<usize>,
}

/// Captured stdout, stderr, and exit status from a completed subprocess.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Abstract subprocess runner enabling deterministic unit tests.
pub trait CommandRunner: Send + Sync {
    fn run(&self, req: CommandRequest) -> Result<CommandOutput, AiError>;
}

/// System subprocess runner enforcing `TERM=dumb`, `NO_COLOR=1`, Windows
/// `CREATE_NO_WINDOW`, bounded monotonic timeout polling, and cooperative
/// [`CancelToken`] termination without joining orphaned grandchild pipes.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, req: CommandRequest) -> Result<CommandOutput, AiError> {
        if req.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(AiError::Cancelled);
        }

        let env_ctx = req.env_context.unwrap_or_else(ProcessEnv::current);
        let adapter = ProcessAdapterFactory::create_for(env_ctx.os);
        let prepared =
            adapter.prepare_batch_invocation(&req.program, &req.args, &env_ctx);

        let mut cmd = Command::new(&prepared.program);
        cmd.args(&prepared.args);
        if req.stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        cmd.env("TERM", "dumb");
        cmd.env("NO_COLOR", "1");
        cmd.env(
            "PATH",
            env_ctx.enriched_path_var_for(&[&prepared.program, &req.program]),
        );
        if let Some(ref cwd) = req.cwd {
            cmd.current_dir(cwd);
        }
        for (k, v) in &req.envs {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|err| {
            AiError::Process(format!(
                "failed to spawn `{}`: {err}",
                prepared.program.display()
            ))
        })?;

        if let Some(payload) = req.stdin_data
            && let Some(mut stdin_pipe) = child.stdin.take()
        {
            std::thread::spawn(move || {
                let _ = stdin_pipe.write_all(&payload);
                let _ = stdin_pipe.flush();
            });
        }

        let max_bytes =
            req.max_output_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);
        let overflowed = Arc::new(AtomicBool::new(false));
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let stdout_handle =
            spawn_bounded_pipe_reader(stdout_pipe, max_bytes, &overflowed);
        let stderr_handle =
            spawn_bounded_pipe_reader(stderr_pipe, max_bytes, &overflowed);

        let deadline = Instant::now() + req.timeout;
        let status = loop {
            if overflowed.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                drop((stdout_handle, stderr_handle));
                return Err(AiError::Process(format!(
                    "`{}` output exceeded {max_bytes} byte limit",
                    prepared.program.display()
                )));
            }
            if let Some(status) = child.try_wait().map_err(|err| {
                AiError::Process(format!(
                    "failed waiting on `{}`: {err}",
                    prepared.program.display()
                ))
            })? {
                break status;
            }
            if req.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                let _ = child.kill();
                let _ = child.wait();
                // Do NOT join pipe readers after kill: grandchildren may keep
                // pipe FDs open and deadlock the caller.
                drop((stdout_handle, stderr_handle));
                return Err(AiError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                drop((stdout_handle, stderr_handle));
                return Err(AiError::Timeout(req.timeout));
            }
            let step = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(25));
            std::thread::sleep(step);
        };

        let stdout_bytes = stdout_handle.join().unwrap_or_default();
        let stderr_bytes = stderr_handle.join().unwrap_or_default();
        if overflowed.load(Ordering::Acquire) {
            return Err(AiError::Process(format!(
                "`{}` output exceeded {max_bytes} byte limit",
                prepared.program.display()
            )));
        }

        Ok(CommandOutput {
            status_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

fn spawn_bounded_pipe_reader<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
    max_bytes: usize,
    overflowed: &Arc<AtomicBool>,
) -> std::thread::JoinHandle<Vec<u8>> {
    let overflow_flag = Arc::clone(overflowed);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let Some(mut pipe) = pipe else {
            return buf;
        };
        let mut chunk = [0_u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf.len().saturating_add(n) > max_bytes {
                        overflow_flag.store(true, Ordering::Release);
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
        }
        buf
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use tempfile::TempDir;

    use super::{
        CommandRequest, CommandRunner, HostOs, ProcessAdapterFactory,
        ProcessEnv, SystemCommandRunner, WINDOWS_BATCH_MAX_ARG_CHARS,
        compact_windows_batch_arg,
    };
    use crate::cancel::CancelToken;
    use crate::error::AiError;

    fn test_env(os: HostOs, dir: &TempDir) -> ProcessEnv {
        ProcessEnv {
            os,
            home: Some(dir.path().to_path_buf()),
            path: OsString::from(dir.path()),
            local_app_data: Some(dir.path().join("local")),
            app_data: Some(dir.path().join("roaming")),
            extra_dirs: Vec::new(),
            use_login_shell_fallback: false,
        }
    }

    #[test]
    fn tri_platform_adapters_report_expected_dirs_and_extensions() {
        let dir = TempDir::new().unwrap();
        let mac = ProcessAdapterFactory::create_for(HostOs::MacOs);
        let lin = ProcessAdapterFactory::create_for(HostOs::Linux);
        let win = ProcessAdapterFactory::create_for(HostOs::Windows);

        let mac_dirs = mac.candidate_bin_dirs(&test_env(HostOs::MacOs, &dir));
        assert!(mac_dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert_eq!(mac.path_separator(), ':');
        assert_eq!(mac.executable_extensions(), &[""]);

        let lin_dirs = lin.candidate_bin_dirs(&test_env(HostOs::Linux, &dir));
        assert!(
            lin_dirs.contains(&PathBuf::from("/home/linuxbrew/.linuxbrew/bin"))
        );
        assert_eq!(lin.path_separator(), ':');

        let win_dirs = win.candidate_bin_dirs(&test_env(HostOs::Windows, &dir));
        assert!(win_dirs.contains(&dir.path().join("roaming").join("npm")));
        assert_eq!(win.path_separator(), ';');
        assert_eq!(win.executable_extensions(), &["", "exe", "cmd", "bat"]);
    }

    #[test]
    fn windows_npm_shim_unwrap_and_traversal_rejection_work_on_all_hosts() {
        let dir = TempDir::new().unwrap();
        let pkg_dir = dir.path().join("node_modules").join("my-cli");
        fs::create_dir_all(&pkg_dir).unwrap();
        let js_path = pkg_dir.join("index.mjs");
        fs::write(&js_path, "// cli entry").unwrap();
        let node_exe = dir.path().join("node.exe");
        fs::write(&node_exe, "fake-node").unwrap();

        let shim_cmd = dir.path().join("my-cli.cmd");
        fs::write(
            &shim_cmd,
            "@ECHO off\r\n\"%~dp0\\node.exe\" \"%~dp0\\node_modules\\my-cli\\index.mjs\" %*\r\n",
        )
        .unwrap();

        let env = test_env(HostOs::Windows, &dir);
        let adapter = ProcessAdapterFactory::create_for(HostOs::Windows);
        let prepared = adapter.prepare_batch_invocation(
            &shim_cmd,
            &["-p".into(), "hello".into()],
            &env,
        );
        assert_eq!(prepared.program, node_exe);
        assert_eq!(
            prepared.args,
            vec![
                js_path.to_string_lossy().into_owned(),
                "-p".into(),
                "hello".into()
            ]
        );
        assert!(!prepared.prefer_stdin_for_large_batch);

        // Traversal with `..` MUST be rejected and fall back to batch mode.
        let evil_cmd = dir.path().join("evil.cmd");
        fs::write(&evil_cmd, "\"%~dp0\\..\\escape.js\" %*\r\n").unwrap();
        let fallback = adapter.prepare_batch_invocation(
            &evil_cmd,
            &["line1\r\nline2".into()],
            &env,
        );
        assert_eq!(fallback.program, evil_cmd);
        assert_eq!(fallback.args, vec!["line1 line2".to_owned()]);
    }

    #[test]
    fn windows_batch_arg_compaction_bounds_length_and_sanitizes_newlines() {
        let huge = format!("HEAD-{}-TAIL", "x\r\n".repeat(3_000));
        let compacted =
            compact_windows_batch_arg(&huge, WINDOWS_BATCH_MAX_ARG_CHARS);
        assert!(compacted.chars().count() <= WINDOWS_BATCH_MAX_ARG_CHARS);
        assert!(!compacted.contains('\r'));
        assert!(!compacted.contains('\n'));
        assert!(compacted.starts_with("HEAD-"));
        assert!(compacted.ends_with("-TAIL"));

        let dir = TempDir::new().unwrap();
        let bat = dir.path().join("generic.bat");
        fs::write(&bat, "@echo off\necho %*\n").unwrap();
        let env = test_env(HostOs::Windows, &dir);
        let adapter = ProcessAdapterFactory::create_for(HostOs::Windows);
        let prepared = adapter.prepare_batch_invocation(&bat, &[huge], &env);
        assert!(prepared.prefer_stdin_for_large_batch);
        assert!(
            prepared.args[0].chars().count() <= WINDOWS_BATCH_MAX_ARG_CHARS
        );
    }

    #[test]
    fn system_command_runner_enforces_timeout_and_cancel() {
        #[cfg(unix)]
        let (prog, sleep_args) =
            (PathBuf::from("sh"), vec!["-c".into(), "sleep 5".into()]);
        #[cfg(windows)]
        let (prog, sleep_args) = (
            PathBuf::from("cmd.exe"),
            vec!["/C".into(), "ping -n 6 127.0.0.1 >nul".into()],
        );

        let runner = SystemCommandRunner;
        let started = Instant::now();
        let err = runner
            .run(CommandRequest {
                program: prog.clone(),
                args: sleep_args.clone(),
                envs: Vec::new(),
                cwd: None,
                stdin_data: None,
                timeout: Duration::from_millis(120),
                cancel: None,
                env_context: None,
                max_output_bytes: None,
            })
            .unwrap_err();
        assert!(
            matches!(err, AiError::Timeout(_)),
            "expected Timeout, got {err:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));

        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            trigger.cancel();
        });
        let cancel_start = Instant::now();
        let cancel_err = runner
            .run(CommandRequest {
                program: prog,
                args: sleep_args,
                envs: Vec::new(),
                cwd: None,
                stdin_data: None,
                timeout: Duration::from_secs(10),
                cancel: Some(cancel),
                env_context: None,
                max_output_bytes: None,
            })
            .unwrap_err();
        assert!(matches!(cancel_err, AiError::Cancelled));
        assert!(cancel_start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn cross_os_semicolon_windows_path_resolves_cleanly_on_any_host() {
        let dir1 = TempDir::new().unwrap();
        let dir2 = TempDir::new().unwrap();
        let expected = dir2.path().join("win-cli.cmd");
        fs::write(&expected, "@echo off\r\n").unwrap();

        let env = ProcessEnv {
            os: HostOs::Windows,
            home: None,
            path: OsString::from(format!(
                "{};{}",
                dir1.path().display(),
                dir2.path().display()
            )),
            local_app_data: None,
            app_data: None,
            extra_dirs: Vec::new(),
            use_login_shell_fallback: false,
        };

        assert_eq!(env.resolve_executable("win-cli"), Some(expected));
    }

    #[test]
    fn tilde_expansion_parent_path_injection_and_output_cap_work() {
        let dir = TempDir::new().unwrap();
        let bin_sub = dir.path().join("custom-bin");
        fs::create_dir_all(&bin_sub).unwrap();
        let exe = bin_sub.join("my-tool");
        fs::write(&exe, "#!/bin/sh\necho ok\n").unwrap();

        let env = test_env(HostOs::MacOs, &dir);
        assert_eq!(
            env.resolve_executable("~/custom-bin/my-tool"),
            Some(exe.clone())
        );

        let enriched = env.enriched_path_var_for(&[&exe]);
        let parts: Vec<PathBuf> = std::env::split_paths(&enriched).collect();
        assert_eq!(parts[0], bin_sub);

        #[cfg(unix)]
        {
            let runner = SystemCommandRunner;
            let err = runner
                .run(CommandRequest {
                    program: PathBuf::from("sh"),
                    args: vec![
                        "-c".into(),
                        "printf '0123456789abcdef0123456789abcdef'".into(),
                    ],
                    envs: Vec::new(),
                    cwd: None,
                    stdin_data: None,
                    timeout: Duration::from_secs(5),
                    cancel: None,
                    env_context: None,
                    max_output_bytes: Some(16),
                })
                .unwrap_err();
            assert!(
                matches!(err, AiError::Process(ref m) if m.contains("byte limit")),
                "expected byte limit error, got {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn extract_sentinel_path_ignores_shell_banner_noise() {
        let raw = "Welcome to zsh!\n__AI_DOCK_PATH_START__/opt/nvm/bin:/usr/bin__AI_DOCK_PATH_END__\nbye\n";
        assert_eq!(
            super::extract_sentinel_path_output(raw),
            Some("/opt/nvm/bin:/usr/bin")
        );
    }
}
