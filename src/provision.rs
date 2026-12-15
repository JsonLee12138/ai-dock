//! Idempotent, namespace-isolated local MCP & Skills provisioner.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::AiError;
use crate::registry::AiRegistry;
use crate::types::{McpServerSpec, SkillSpec};

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MANIFEST_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProvisionTargetKind {
    Cli(String),
    Acp(String),
    SharedAgents,
    ProjectAgents(PathBuf),
}

/// Target tool or shared skill directory for environment provisioning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvisionTarget {
    kind: ProvisionTargetKind,
    home_override: Option<PathBuf>,
}

impl ProvisionTarget {
    /// Targets a registered local CLI specification by `id` or alias.
    pub fn cli(spec_id: impl Into<String>) -> Self {
        Self {
            kind: ProvisionTargetKind::Cli(spec_id.into()),
            home_override: None,
        }
    }

    /// Targets a registered local ACP specification by `id` or alias.
    pub fn acp(spec_id: impl Into<String>) -> Self {
        Self {
            kind: ProvisionTargetKind::Acp(spec_id.into()),
            home_override: None,
        }
    }

    /// Targets the shared user agents directory (`~/.agents/skills/`).
    pub const fn shared_agents() -> Self {
        Self {
            kind: ProvisionTargetKind::SharedAgents,
            home_override: None,
        }
    }

    /// Targets a project-scoped `.agents/skills/` and `.mcp.json` under `root`.
    pub fn project_agents(root: impl Into<PathBuf>) -> Self {
        Self {
            kind: ProvisionTargetKind::ProjectAgents(root.into()),
            home_override: None,
        }
    }

    /// Overrides the home directory used for resolving config/manifest paths.
    #[must_use]
    pub fn with_home_override(mut self, home: impl Into<PathBuf>) -> Self {
        self.home_override = Some(home.into());
        self
    }
}

/// Namespaced collection of MCP servers and skills to synchronize.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvisionBundle {
    /// Host application namespace isolating managed keys and directories.
    pub app_namespace: String,
    /// MCP servers to provision under `app_namespace`.
    pub mcp_servers: Vec<McpServerSpec>,
    /// Agent skills to provision under `app_namespace`.
    pub skills: Vec<SkillSpec>,
}

impl ProvisionBundle {
    /// Creates an empty bundle scoped to `app_namespace`.
    pub fn new(app_namespace: impl Into<String>) -> Self {
        Self {
            app_namespace: app_namespace.into(),
            mcp_servers: Vec::new(),
            skills: Vec::new(),
        }
    }

    /// Appends an MCP server to this provisioning bundle.
    #[must_use]
    pub fn with_mcp_server(mut self, server: McpServerSpec) -> Self {
        self.mcp_servers.push(server);
        self
    }

    /// Appends a skill to this provisioning bundle.
    #[must_use]
    pub fn with_skill(mut self, skill: SkillSpec) -> Self {
        self.skills.push(skill);
        self
    }
}

/// Synchronization status returned by [`crate::AiDock::check_provision`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProvisionStatus {
    /// Manifest digest and managed artifacts on disk match the bundle.
    Ready,
    /// Previous manifest exists, but digest differs or artifacts are missing.
    Outdated,
    /// No manifest exists for this `(target, app_namespace)`.
    Missing,
}

/// Receipt describing filesystem changes from provisioning or unprovisioning.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProvisionReceipt {
    /// Config files, skill files, or manifests written or updated.
    pub modified_paths: Vec<PathBuf>,
    /// Stale or unprovisioned paths removed.
    pub removed_paths: Vec<PathBuf>,
    /// `true` when the bundle matched disk state and zero writes occurred.
    pub skipped_unchanged: bool,
    /// Non-fatal warnings (e.g. target tool lacks a standard MCP config file).
    pub warnings: Vec<String>,
}

/// Idempotent, namespace-isolated MCP & Skills environment provisioner.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EnvProvisioner;

impl EnvProvisioner {
    /// Checks whether the target environment already matches `bundle`.
    pub(crate) fn check_provision(
        registry: &AiRegistry,
        target: &ProvisionTarget,
        bundle: &ProvisionBundle,
    ) -> Result<ProvisionStatus, AiError> {
        validate_bundle(bundle)?;
        let resolved = resolve_target(registry, target, &bundle.app_namespace)?;
        let digest = compute_bundle_digest(&resolved.target_key, bundle);

        if !resolved.manifest_path.exists() {
            return Ok(ProvisionStatus::Missing);
        }

        let Some(manifest) = read_manifest(&resolved.manifest_path) else {
            return Ok(ProvisionStatus::Outdated);
        };

        if manifest.version != MANIFEST_VERSION
            || manifest.digest_sha256 != digest
            || manifest.app_namespace != bundle.app_namespace
            || manifest.target_key != resolved.target_key
        {
            return Ok(ProvisionStatus::Outdated);
        }

        if artifacts_present_on_disk(&resolved, bundle)? {
            Ok(ProvisionStatus::Ready)
        } else {
            Ok(ProvisionStatus::Outdated)
        }
    }

    /// Synchronizes `bundle` into `target` atomically and idempotently.
    pub(crate) fn provision(
        registry: &AiRegistry,
        target: &ProvisionTarget,
        bundle: &ProvisionBundle,
    ) -> Result<ProvisionReceipt, AiError> {
        validate_bundle(bundle)?;
        let resolved = resolve_target(registry, target, &bundle.app_namespace)?;
        let digest = compute_bundle_digest(&resolved.target_key, bundle);

        let unsupported_mcp_warning = if resolved.mcp.is_none()
            && !bundle.mcp_servers.is_empty()
        {
            Some(format!(
                "target `{}` has no standardized local MCP config file; {} MCP server(s) skipped",
                resolved.display_label,
                bundle.mcp_servers.len()
            ))
        } else {
            None
        };

        let existing_manifest = read_manifest(&resolved.manifest_path);
        if let Some(ref manifest) = existing_manifest
            && manifest.version == MANIFEST_VERSION
            && manifest.digest_sha256 == digest
            && manifest.app_namespace == bundle.app_namespace
            && manifest.target_key == resolved.target_key
            && artifacts_present_on_disk(&resolved, bundle)?
        {
            let mut receipt = ProvisionReceipt {
                skipped_unchanged: true,
                ..Default::default()
            };
            if let Some(warning) = unsupported_mcp_warning {
                receipt.warnings.push(warning);
            }
            return Ok(receipt);
        }

        let mut receipt = ProvisionReceipt::default();
        if let Some(warning) = unsupported_mcp_warning {
            receipt.warnings.push(warning);
        }

        let desired_mcp_keys: Vec<String> = bundle
            .mcp_servers
            .iter()
            .map(|s| namespaced_mcp_key(&bundle.app_namespace, s.name()))
            .collect();
        let desired_mcp_set: BTreeSet<&str> =
            desired_mcp_keys.iter().map(String::as_str).collect();

        let prev_mcp_keys: Vec<String> = existing_manifest
            .as_ref()
            .map(|m| m.mcp_keys.clone())
            .unwrap_or_default();
        let stale_mcp_keys: Vec<String> = prev_mcp_keys
            .into_iter()
            .filter(|k| !desired_mcp_set.contains(k.as_str()))
            .collect();

        let mut mcp_config_path = None;
        if let Some(ref mcp_target) = resolved.mcp {
            let should_touch = !bundle.mcp_servers.is_empty()
                || (!stale_mcp_keys.is_empty() && mcp_target.path.exists());
            if should_touch {
                let adapter = McpAdapterFactory::create(mcp_target.format);
                let changed = adapter.apply(
                    &mcp_target.path,
                    &bundle.app_namespace,
                    &bundle.mcp_servers,
                    &stale_mcp_keys,
                )?;
                if changed {
                    receipt.modified_paths.push(mcp_target.path.clone());
                }
            }
            if !bundle.mcp_servers.is_empty() {
                mcp_config_path = Some(mcp_target.path.clone());
            }
        }

        let desired_skill_dirs: Vec<String> = bundle
            .skills
            .iter()
            .map(|s| namespaced_skill_dir(&bundle.app_namespace, &s.name))
            .collect();
        let desired_skill_set: BTreeSet<&str> =
            desired_skill_dirs.iter().map(String::as_str).collect();

        if let Some(ref prev) = existing_manifest {
            for old_dir_name in &prev.skill_dirs {
                if !desired_skill_set.contains(old_dir_name.as_str()) {
                    let old_path = resolved.skills_dir.join(old_dir_name);
                    if old_path.exists() {
                        fs::remove_dir_all(&old_path)?;
                        receipt.removed_paths.push(old_path);
                    }
                }
            }
        }

        SkillDirSyncAdapter::sync_all(
            &resolved.skills_dir,
            &bundle.app_namespace,
            &bundle.skills,
            &mut receipt,
        )?;

        let recorded_mcp_keys = if resolved.mcp.is_some() {
            desired_mcp_keys
        } else {
            Vec::new()
        };
        let manifest = ProvisionManifest {
            version: MANIFEST_VERSION,
            target_key: resolved.target_key,
            app_namespace: bundle.app_namespace.clone(),
            digest_sha256: digest,
            mcp_config_path,
            mcp_keys: recorded_mcp_keys,
            skills_dir: resolved.skills_dir,
            skill_dirs: desired_skill_dirs,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| AiError::Provision(e.to_string()))?;
        atomic_write(&resolved.manifest_path, &manifest_bytes)?;
        receipt.modified_paths.push(resolved.manifest_path);

        Ok(receipt)
    }

    /// Removes all MCP keys, skill directories, and the manifest recorded for
    /// `app_namespace`.
    pub(crate) fn unprovision(
        registry: &AiRegistry,
        target: &ProvisionTarget,
        app_namespace: &str,
    ) -> Result<ProvisionReceipt, AiError> {
        validate_identifier("app_namespace", app_namespace)?;
        let resolved = resolve_target(registry, target, app_namespace)?;
        let existing_manifest = read_manifest(&resolved.manifest_path);

        let mut receipt = ProvisionReceipt::default();

        if let Some(ref mcp_target) = resolved.mcp
            && mcp_target.path.exists()
        {
            let adapter = McpAdapterFactory::create(mcp_target.format);
            let changed = if let Some(ref manifest) = existing_manifest {
                adapter.remove_keys(
                    &mcp_target.path,
                    &manifest.mcp_keys,
                    None,
                )?
            } else {
                let protected = collect_sibling_mcp_keys(
                    &resolved.manifest_path,
                    &resolved.target_key,
                    app_namespace,
                );
                let ns_prefix = format!("{app_namespace}__");
                adapter.remove_keys(
                    &mcp_target.path,
                    &[],
                    Some((&ns_prefix, &protected)),
                )?
            };
            if changed {
                receipt.modified_paths.push(mcp_target.path.clone());
            }
        }

        if let Some(ref manifest) = existing_manifest {
            for dir_name in &manifest.skill_dirs {
                let dir_path = manifest.skills_dir.join(dir_name);
                if dir_path.exists() {
                    fs::remove_dir_all(&dir_path)?;
                    receipt.removed_paths.push(dir_path);
                }
            }
        }

        if resolved.manifest_path.exists() {
            fs::remove_file(&resolved.manifest_path)?;
            receipt.removed_paths.push(resolved.manifest_path);
        }

        if receipt.modified_paths.is_empty() && receipt.removed_paths.is_empty()
        {
            receipt.skipped_unchanged = true;
        }

        Ok(receipt)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpFormat {
    StandardJson,
    CodexToml,
    OpenCodeJson,
}

#[derive(Clone, Debug)]
struct McpTargetSpec {
    path: PathBuf,
    format: McpFormat,
}

#[derive(Clone, Debug)]
struct ResolvedTarget {
    target_key: String,
    display_label: String,
    mcp: Option<McpTargetSpec>,
    skills_dir: PathBuf,
    manifest_path: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProvisionManifest {
    version: u32,
    target_key: String,
    app_namespace: String,
    digest_sha256: String,
    mcp_config_path: Option<PathBuf>,
    mcp_keys: Vec<String>,
    skills_dir: PathBuf,
    skill_dirs: Vec<String>,
}

fn validate_identifier(label: &str, value: &str) -> Result<(), AiError> {
    if value.is_empty()
        || value.trim().is_empty()
        || value.trim() != value
        || value == "."
        || value.contains('/')
        || value.contains('\\')
        || value.contains("..")
        || value.chars().any(|ch| ch == '\0' || ch.is_control())
    {
        return Err(AiError::InvalidConfig(format!(
            "invalid {label} {value:?}: must be non-empty without path separators, `..`, or control characters"
        )));
    }
    Ok(())
}

fn validate_resource_rel_path(rel_path: &str) -> Result<PathBuf, AiError> {
    if rel_path.is_empty()
        || rel_path.contains('\0')
        || rel_path.chars().any(char::is_control)
        || rel_path.starts_with('/')
        || rel_path.starts_with('\\')
    {
        return Err(AiError::InvalidConfig(format!(
            "invalid skill resource path {rel_path:?}"
        )));
    }
    let mut out = PathBuf::new();
    for seg in rel_path.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(AiError::InvalidConfig(format!(
                "invalid segment in skill resource path {rel_path:?}"
            )));
        }
        out.push(seg);
    }
    if out
        .to_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("SKILL.md"))
    {
        return Err(AiError::InvalidConfig(
            "skill resource path cannot overwrite SKILL.md".to_owned(),
        ));
    }
    Ok(out)
}

fn validate_bundle(bundle: &ProvisionBundle) -> Result<(), AiError> {
    validate_identifier("app_namespace", &bundle.app_namespace)?;
    for server in &bundle.mcp_servers {
        validate_identifier("mcp_server.name", server.name())?;
    }
    for skill in &bundle.skills {
        validate_identifier("skill.name", &skill.name)?;
        for (rel_path, _) in &skill.resources {
            validate_resource_rel_path(rel_path)?;
        }
    }
    Ok(())
}

fn resolve_home(target: &ProvisionTarget) -> Result<PathBuf, AiError> {
    target
        .home_override
        .clone()
        .or_else(std::env::home_dir)
        .ok_or_else(|| {
            AiError::Provision("unable to resolve home directory".to_owned())
        })
}

fn canonical_tool_id(id: &str) -> String {
    match id.trim().to_ascii_lowercase().as_str() {
        "workbuddy" | "codebuddy" => "codebuddy".to_owned(),
        "traecli" | "trae" => "trae".to_owned(),
        "qodercli" | "qoder" => "qoder".to_owned(),
        other => other.to_owned(),
    }
}

fn map_tool_paths(
    home: &Path,
    canonical_id: &str,
) -> (Option<McpTargetSpec>, PathBuf) {
    match canonical_id {
        "claude" => (
            Some(McpTargetSpec {
                path: home.join(".claude.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".claude").join("skills"),
        ),
        "codex" => (
            Some(McpTargetSpec {
                path: home.join(".codex").join("config.toml"),
                format: McpFormat::CodexToml,
            }),
            home.join(".codex").join("skills"),
        ),
        "opencode" => (
            Some(McpTargetSpec {
                path: home
                    .join(".config")
                    .join("opencode")
                    .join("opencode.json"),
                format: McpFormat::OpenCodeJson,
            }),
            home.join(".config").join("opencode").join("skills"),
        ),
        "gemini" => (
            Some(McpTargetSpec {
                path: home.join(".gemini").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".gemini").join("skills"),
        ),
        "codebuddy" => (
            Some(McpTargetSpec {
                path: home.join(".codebuddy").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".codebuddy").join("skills"),
        ),
        "trae" => (
            Some(McpTargetSpec {
                path: home.join(".trae").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".trae").join("skills"),
        ),
        "kimi" => (
            Some(McpTargetSpec {
                path: home.join(".kimi").join("mcp.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".kimi").join("skills"),
        ),
        "qwen" => (
            Some(McpTargetSpec {
                path: home.join(".qwen").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".qwen").join("skills"),
        ),
        "qoder" => (
            Some(McpTargetSpec {
                path: home.join(".qoder").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".qoder").join("skills"),
        ),
        "iflow" => (
            Some(McpTargetSpec {
                path: home.join(".iflow").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".iflow").join("skills"),
        ),
        "agy" => (
            Some(McpTargetSpec {
                path: home
                    .join(".gemini")
                    .join("antigravity")
                    .join("mcp_config.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".gemini").join("antigravity").join("skills"),
        ),
        "cursor" => (
            Some(McpTargetSpec {
                path: home.join(".cursor").join("mcp.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".cursor").join("skills"),
        ),
        "copilot" => (
            Some(McpTargetSpec {
                path: home.join(".copilot").join("mcp-config.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".copilot").join("skills"),
        ),
        "cline" => (
            Some(McpTargetSpec {
                path: home.join(".cline").join("mcp_settings.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".cline").join("skills"),
        ),
        "kiro" => (
            Some(McpTargetSpec {
                path: home.join(".kiro").join("settings").join("mcp.json"),
                format: McpFormat::StandardJson,
            }),
            home.join(".kiro").join("skills"),
        ),
        other => (None, home.join(format!(".{other}")).join("skills")),
    }
}

fn resolve_target(
    registry: &AiRegistry,
    target: &ProvisionTarget,
    app_namespace: &str,
) -> Result<ResolvedTarget, AiError> {
    match &target.kind {
        ProvisionTargetKind::Cli(id) => {
            let spec = registry
                .cli_spec(id)
                .ok_or_else(|| AiError::UnknownSpec(id.clone()))?;
            let canonical = canonical_tool_id(&spec.id);
            let home = resolve_home(target)?;
            let target_key = format!("cli-{canonical}");
            let (mcp, skills_dir) = map_tool_paths(&home, &canonical);
            let manifest_path =
                manifest_file_path(&home, &target_key, app_namespace);
            Ok(ResolvedTarget {
                target_key,
                display_label: format!("cli:{canonical}"),
                mcp,
                skills_dir,
                manifest_path,
            })
        }
        ProvisionTargetKind::Acp(id) => {
            let spec = registry
                .acp_spec(id)
                .ok_or_else(|| AiError::UnknownSpec(id.clone()))?;
            let canonical = canonical_tool_id(&spec.id);
            let home = resolve_home(target)?;
            let target_key = format!("acp-{canonical}");
            let (mcp, skills_dir) = map_tool_paths(&home, &canonical);
            let manifest_path =
                manifest_file_path(&home, &target_key, app_namespace);
            Ok(ResolvedTarget {
                target_key,
                display_label: format!("acp:{canonical}"),
                mcp,
                skills_dir,
                manifest_path,
            })
        }
        ProvisionTargetKind::SharedAgents => {
            let home = resolve_home(target)?;
            let target_key = "shared-agents".to_owned();
            let manifest_path =
                manifest_file_path(&home, &target_key, app_namespace);
            Ok(ResolvedTarget {
                target_key,
                display_label: "shared-agents".to_owned(),
                mcp: None,
                skills_dir: home.join(".agents").join("skills"),
                manifest_path,
            })
        }
        ProvisionTargetKind::ProjectAgents(root) => {
            let normalized = normalize_project_key_input(root);
            let mut hasher = Sha256::new();
            hasher.update(normalized.as_bytes());
            let hash = hex_encode(&hasher.finalize());
            let target_key = format!("project-{}", &hash[..16]);

            let manifest_home = target
                .home_override
                .clone()
                .or_else(std::env::home_dir)
                .unwrap_or_else(|| root.clone());
            let manifest_path =
                manifest_file_path(&manifest_home, &target_key, app_namespace);
            Ok(ResolvedTarget {
                target_key,
                display_label: format!("project:{}", root.display()),
                mcp: Some(McpTargetSpec {
                    path: root.join(".mcp.json"),
                    format: McpFormat::StandardJson,
                }),
                skills_dir: root.join(".agents").join("skills"),
                manifest_path,
            })
        }
    }
}

fn normalize_project_key_input(root: &Path) -> String {
    let abs = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut parts = Vec::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => {
                parts.push(p.as_os_str().to_string_lossy().into_owned());
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_owned()),
            Component::Normal(s) => {
                parts.push(s.to_string_lossy().into_owned());
            }
        }
    }
    parts.join("/")
}

fn manifest_file_path(
    home: &Path,
    target_key: &str,
    app_namespace: &str,
) -> PathBuf {
    home.join(".ai-dock")
        .join("manifests")
        .join(format!("{target_key}-{app_namespace}.json"))
}

fn namespaced_mcp_key(app_namespace: &str, server_name: &str) -> String {
    format!("{app_namespace}__{server_name}")
}

fn namespaced_skill_dir(app_namespace: &str, skill_name: &str) -> String {
    format!("{app_namespace}-{skill_name}")
}

fn compute_bundle_digest(target_key: &str, bundle: &ProvisionBundle) -> String {
    let mut hasher = Sha256::new();
    update_len_prefixed(&mut hasher, b"v1");
    update_len_prefixed(&mut hasher, target_key.as_bytes());
    update_len_prefixed(&mut hasher, bundle.app_namespace.as_bytes());

    let mut servers_count_buf = [0_u8; 8];
    servers_count_buf
        .copy_from_slice(&(bundle.mcp_servers.len() as u64).to_le_bytes());
    hasher.update(servers_count_buf);
    for server in &bundle.mcp_servers {
        match server {
            McpServerSpec::Stdio {
                name,
                command,
                args,
                env,
            } => {
                hasher.update([1]);
                update_len_prefixed(&mut hasher, name.as_bytes());
                update_len_prefixed(&mut hasher, command.as_bytes());
                hasher.update((args.len() as u64).to_le_bytes());
                for arg in args {
                    update_len_prefixed(&mut hasher, arg.as_bytes());
                }
                hasher.update((env.len() as u64).to_le_bytes());
                for (k, v) in env {
                    update_len_prefixed(&mut hasher, k.as_bytes());
                    update_len_prefixed(&mut hasher, v.as_bytes());
                }
            }
            McpServerSpec::StreamableHttp { name, url, headers } => {
                hasher.update([2]);
                update_len_prefixed(&mut hasher, name.as_bytes());
                update_len_prefixed(&mut hasher, url.as_bytes());
                hasher.update((headers.len() as u64).to_le_bytes());
                for (k, v) in headers {
                    update_len_prefixed(&mut hasher, k.as_bytes());
                    update_len_prefixed(&mut hasher, v.as_bytes());
                }
            }
        }
    }

    hasher.update((bundle.skills.len() as u64).to_le_bytes());
    for skill in &bundle.skills {
        update_len_prefixed(&mut hasher, skill.name.as_bytes());
        update_len_prefixed(&mut hasher, skill.description.as_bytes());
        update_len_prefixed(&mut hasher, skill.body.as_bytes());
        hasher.update((skill.allowed_tools.len() as u64).to_le_bytes());
        for tool in &skill.allowed_tools {
            update_len_prefixed(&mut hasher, tool.as_bytes());
        }
        hasher.update((skill.resources.len() as u64).to_le_bytes());
        for (rel, body) in &skill.resources {
            update_len_prefixed(&mut hasher, rel.as_bytes());
            update_len_prefixed(&mut hasher, body.as_bytes());
        }
    }

    hex_encode(&hasher.finalize())
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn read_manifest(path: &Path) -> Option<ProvisionManifest> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn collect_sibling_mcp_keys(
    manifest_path: &Path,
    target_key: &str,
    excluded_namespace: &str,
) -> BTreeSet<String> {
    let mut protected = BTreeSet::new();
    let Some(dir) = manifest_path.parent() else {
        return protected;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return protected;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == manifest_path || !path.is_file() {
            continue;
        }
        if let Some(manifest) = read_manifest(&path)
            && manifest.target_key == target_key
            && manifest.app_namespace != excluded_namespace
        {
            protected.extend(manifest.mcp_keys);
        }
    }
    protected
}

fn artifacts_present_on_disk(
    resolved: &ResolvedTarget,
    bundle: &ProvisionBundle,
) -> Result<bool, AiError> {
    if let Some(ref mcp_target) = resolved.mcp
        && !bundle.mcp_servers.is_empty()
    {
        if !mcp_target.path.is_file() {
            return Ok(false);
        }
        let keys: Vec<String> = bundle
            .mcp_servers
            .iter()
            .map(|s| namespaced_mcp_key(&bundle.app_namespace, s.name()))
            .collect();
        let adapter = McpAdapterFactory::create(mcp_target.format);
        if !adapter.has_keys(&mcp_target.path, &keys)? {
            return Ok(false);
        }
    }

    for skill in &bundle.skills {
        let dir_name = namespaced_skill_dir(&bundle.app_namespace, &skill.name);
        let skill_dir = resolved.skills_dir.join(dir_name);
        if !skill_dir.join("SKILL.md").is_file() {
            return Ok(false);
        }
        for (rel, _) in &skill.resources {
            let rel_path = validate_resource_rel_path(rel)?;
            if !skill_dir.join(rel_path).is_file() {
                return Ok(false);
            }
        }
    }

    Ok(true)
}

trait McpConfigAdapter: Send + Sync {
    fn has_keys(&self, path: &Path, keys: &[String]) -> Result<bool, AiError>;
    fn apply(
        &self,
        path: &Path,
        namespace: &str,
        servers: &[McpServerSpec],
        stale_keys: &[String],
    ) -> Result<bool, AiError>;
    fn remove_keys(
        &self,
        path: &Path,
        recorded_keys: &[String],
        fallback_prefix: Option<(&str, &BTreeSet<String>)>,
    ) -> Result<bool, AiError>;
}

struct McpAdapterFactory;

impl McpAdapterFactory {
    fn create(format: McpFormat) -> Box<dyn McpConfigAdapter> {
        match format {
            McpFormat::StandardJson => Box::new(StandardJsonMcpAdapter),
            McpFormat::CodexToml => Box::new(CodexTomlMcpAdapter),
            McpFormat::OpenCodeJson => Box::new(OpenCodeJsonMcpAdapter),
        }
    }
}

struct StandardJsonMcpAdapter;

impl McpConfigAdapter for StandardJsonMcpAdapter {
    fn has_keys(&self, path: &Path, keys: &[String]) -> Result<bool, AiError> {
        json_has_keys(path, "mcpServers", keys)
    }

    fn apply(
        &self,
        path: &Path,
        namespace: &str,
        servers: &[McpServerSpec],
        stale_keys: &[String],
    ) -> Result<bool, AiError> {
        apply_json_mcp(
            path,
            "mcpServers",
            namespace,
            servers,
            stale_keys,
            standard_json_server_value,
        )
    }

    fn remove_keys(
        &self,
        path: &Path,
        recorded_keys: &[String],
        fallback_prefix: Option<(&str, &BTreeSet<String>)>,
    ) -> Result<bool, AiError> {
        remove_json_mcp_keys(path, "mcpServers", recorded_keys, fallback_prefix)
    }
}

struct OpenCodeJsonMcpAdapter;

impl McpConfigAdapter for OpenCodeJsonMcpAdapter {
    fn has_keys(&self, path: &Path, keys: &[String]) -> Result<bool, AiError> {
        json_has_keys(path, "mcp", keys)
    }

    fn apply(
        &self,
        path: &Path,
        namespace: &str,
        servers: &[McpServerSpec],
        stale_keys: &[String],
    ) -> Result<bool, AiError> {
        apply_json_mcp(
            path,
            "mcp",
            namespace,
            servers,
            stale_keys,
            opencode_json_server_value,
        )
    }

    fn remove_keys(
        &self,
        path: &Path,
        recorded_keys: &[String],
        fallback_prefix: Option<(&str, &BTreeSet<String>)>,
    ) -> Result<bool, AiError> {
        remove_json_mcp_keys(path, "mcp", recorded_keys, fallback_prefix)
    }
}

fn read_json_object(path: &Path) -> Result<Option<serde_json::Value>, AiError> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    if raw.trim().is_empty() {
        return Ok(Some(serde_json::Value::Object(serde_json::Map::new())));
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| {
            AiError::Provision(format!(
                "invalid JSON in `{}`: {e}",
                path.display()
            ))
        })?;
    if !parsed.is_object() {
        return Err(AiError::Provision(format!(
            "expected JSON object root in `{}`",
            path.display()
        )));
    }
    Ok(Some(parsed))
}

fn json_has_keys(
    path: &Path,
    container_key: &str,
    keys: &[String],
) -> Result<bool, AiError> {
    let Some(root) = read_json_object(path)? else {
        return Ok(keys.is_empty());
    };
    let Some(container) = root.get(container_key).and_then(|v| v.as_object())
    else {
        return Ok(keys.is_empty());
    };
    Ok(keys.iter().all(|k| container.contains_key(k)))
}

fn apply_json_mcp<F>(
    path: &Path,
    container_key: &str,
    namespace: &str,
    servers: &[McpServerSpec],
    stale_keys: &[String],
    encode_server: F,
) -> Result<bool, AiError>
where
    F: Fn(&McpServerSpec) -> serde_json::Value,
{
    let original = read_json_object(path)?;
    let mut root = original
        .clone()
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));

    let root_obj = root.as_object_mut().ok_or_else(|| {
        AiError::Provision(format!(
            "expected JSON object root in `{}`",
            path.display()
        ))
    })?;

    let entry = root_obj
        .entry(container_key.to_owned())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let container = entry.as_object_mut().ok_or_else(|| {
        AiError::Provision(format!(
            "expected `{container_key}` to be a JSON object in `{}`",
            path.display()
        ))
    })?;

    for stale in stale_keys {
        container.remove(stale);
    }
    for server in servers {
        let key = namespaced_mcp_key(namespace, server.name());
        container.insert(key, encode_server(server));
    }

    if original.as_ref() == Some(&root) {
        return Ok(false);
    }

    let mut bytes = serde_json::to_vec_pretty(&root)
        .map_err(|e| AiError::Provision(e.to_string()))?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)?;
    Ok(true)
}

fn remove_json_mcp_keys(
    path: &Path,
    container_key: &str,
    recorded_keys: &[String],
    fallback_prefix: Option<(&str, &BTreeSet<String>)>,
) -> Result<bool, AiError> {
    let Some(original) = read_json_object(path)? else {
        return Ok(false);
    };
    let mut root = original.clone();
    let Some(root_obj) = root.as_object_mut() else {
        return Ok(false);
    };
    let Some(container) = root_obj
        .get_mut(container_key)
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(false);
    };

    for key in recorded_keys {
        container.remove(key);
    }
    if let Some((ns_prefix, protected_keys)) = fallback_prefix {
        let matching: Vec<String> = container
            .keys()
            .filter(|k| {
                k.starts_with(ns_prefix) && !protected_keys.contains(*k)
            })
            .cloned()
            .collect();
        for key in matching {
            container.remove(&key);
        }
    }

    if original == root {
        return Ok(false);
    }

    let mut bytes = serde_json::to_vec_pretty(&root)
        .map_err(|e| AiError::Provision(e.to_string()))?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)?;
    Ok(true)
}

fn standard_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "command".to_owned(),
                serde_json::Value::String(command.clone()),
            );
            obj.insert(
                "args".to_owned(),
                serde_json::Value::Array(
                    args.iter()
                        .map(|a| serde_json::Value::String(a.clone()))
                        .collect(),
                ),
            );
            if !env.is_empty() {
                let mut env_obj = serde_json::Map::new();
                for (k, v) in env {
                    env_obj.insert(
                        k.clone(),
                        serde_json::Value::String(v.clone()),
                    );
                }
                obj.insert(
                    "env".to_owned(),
                    serde_json::Value::Object(env_obj),
                );
            }
            serde_json::Value::Object(obj)
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("http".to_owned()),
            );
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            if !headers.is_empty() {
                let mut hdr_obj = serde_json::Map::new();
                for (k, v) in headers {
                    hdr_obj.insert(
                        k.clone(),
                        serde_json::Value::String(v.clone()),
                    );
                }
                obj.insert(
                    "headers".to_owned(),
                    serde_json::Value::Object(hdr_obj),
                );
            }
            serde_json::Value::Object(obj)
        }
    }
}

fn opencode_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("local".to_owned()),
            );
            let mut cmd_arr = Vec::with_capacity(args.len() + 1);
            cmd_arr.push(serde_json::Value::String(command.clone()));
            for arg in args {
                cmd_arr.push(serde_json::Value::String(arg.clone()));
            }
            obj.insert("command".to_owned(), serde_json::Value::Array(cmd_arr));
            if !env.is_empty() {
                let mut env_obj = serde_json::Map::new();
                for (k, v) in env {
                    env_obj.insert(
                        k.clone(),
                        serde_json::Value::String(v.clone()),
                    );
                }
                obj.insert(
                    "environment".to_owned(),
                    serde_json::Value::Object(env_obj),
                );
            }
            obj.insert("enabled".to_owned(), serde_json::Value::Bool(true));
            serde_json::Value::Object(obj)
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("remote".to_owned()),
            );
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            if !headers.is_empty() {
                let mut hdr_obj = serde_json::Map::new();
                for (k, v) in headers {
                    hdr_obj.insert(
                        k.clone(),
                        serde_json::Value::String(v.clone()),
                    );
                }
                obj.insert(
                    "headers".to_owned(),
                    serde_json::Value::Object(hdr_obj),
                );
            }
            obj.insert("enabled".to_owned(), serde_json::Value::Bool(true));
            serde_json::Value::Object(obj)
        }
    }
}

struct CodexTomlMcpAdapter;

impl McpConfigAdapter for CodexTomlMcpAdapter {
    fn has_keys(&self, path: &Path, keys: &[String]) -> Result<bool, AiError> {
        if !path.exists() {
            return Ok(keys.is_empty());
        }
        let raw = fs::read_to_string(path)?;
        let doc: toml_edit::DocumentMut = raw.parse().map_err(|e| {
            AiError::Provision(format!(
                "invalid TOML in `{}`: {e}",
                path.display()
            ))
        })?;
        let Some(tbl) = doc.get("mcp_servers").and_then(|v| v.as_table())
        else {
            return Ok(keys.is_empty());
        };
        Ok(keys.iter().all(|k| tbl.contains_key(k)))
    }

    fn apply(
        &self,
        path: &Path,
        namespace: &str,
        servers: &[McpServerSpec],
        stale_keys: &[String],
    ) -> Result<bool, AiError> {
        let original_raw = if path.exists() {
            Some(fs::read_to_string(path)?)
        } else {
            None
        };

        let mut doc: toml_edit::DocumentMut = match original_raw {
            Some(ref raw) => raw.parse().map_err(|e| {
                AiError::Provision(format!(
                    "invalid TOML in `{}`: {e}",
                    path.display()
                ))
            })?,
            None => toml_edit::DocumentMut::new(),
        };

        if doc.get("mcp_servers").is_none() {
            let mut tbl = toml_edit::Table::new();
            tbl.set_implicit(true);
            doc.insert("mcp_servers", toml_edit::Item::Table(tbl));
        }

        let mcp_table = doc
            .get_mut("mcp_servers")
            .and_then(|item| item.as_table_mut())
            .ok_or_else(|| {
                AiError::Provision(format!(
                    "expected `[mcp_servers]` table in `{}`",
                    path.display()
                ))
            })?;

        for stale in stale_keys {
            mcp_table.remove(stale);
        }
        for server in servers {
            let key = namespaced_mcp_key(namespace, server.name());
            mcp_table.insert(&key, codex_toml_server_item(server));
        }

        let rendered = doc.to_string();
        if original_raw.as_deref() == Some(rendered.as_str()) {
            return Ok(false);
        }

        atomic_write(path, rendered.as_bytes())?;
        Ok(true)
    }

    fn remove_keys(
        &self,
        path: &Path,
        recorded_keys: &[String],
        fallback_prefix: Option<(&str, &BTreeSet<String>)>,
    ) -> Result<bool, AiError> {
        if !path.exists() {
            return Ok(false);
        }
        let original_raw = fs::read_to_string(path)?;
        let mut doc: toml_edit::DocumentMut =
            original_raw.parse().map_err(|e| {
                AiError::Provision(format!(
                    "invalid TOML in `{}`: {e}",
                    path.display()
                ))
            })?;

        let Some(mcp_table) = doc
            .get_mut("mcp_servers")
            .and_then(|item| item.as_table_mut())
        else {
            return Ok(false);
        };

        for key in recorded_keys {
            mcp_table.remove(key);
        }
        if let Some((ns_prefix, protected_keys)) = fallback_prefix {
            let matching: Vec<String> = mcp_table
                .iter()
                .filter(|(k, _)| {
                    k.starts_with(ns_prefix) && !protected_keys.contains(*k)
                })
                .map(|(k, _)| k.to_owned())
                .collect();
            for key in matching {
                mcp_table.remove(&key);
            }
        }

        let rendered = doc.to_string();
        if rendered == original_raw {
            return Ok(false);
        }

        atomic_write(path, rendered.as_bytes())?;
        Ok(true)
    }
}

fn codex_toml_server_item(server: &McpServerSpec) -> toml_edit::Item {
    let mut tbl = toml_edit::Table::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            tbl.insert("command", toml_edit::value(command.as_str()));
            let mut arr = toml_edit::Array::new();
            for arg in args {
                arr.push(arg.as_str());
            }
            tbl.insert("args", toml_edit::value(arr));
            if !env.is_empty() {
                let mut env_tbl = toml_edit::InlineTable::new();
                for (k, v) in env {
                    env_tbl
                        .insert(k.as_str(), toml_edit::Value::from(v.as_str()));
                }
                tbl.insert("env", toml_edit::value(env_tbl));
            }
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            tbl.insert("url", toml_edit::value(url.as_str()));
            if !headers.is_empty() {
                let mut hdr_tbl = toml_edit::InlineTable::new();
                for (k, v) in headers {
                    hdr_tbl
                        .insert(k.as_str(), toml_edit::Value::from(v.as_str()));
                }
                tbl.insert("http_headers", toml_edit::value(hdr_tbl));
            }
        }
    }
    toml_edit::Item::Table(tbl)
}

struct SkillDirSyncAdapter;

impl SkillDirSyncAdapter {
    fn sync_all(
        skills_root: &Path,
        namespace: &str,
        skills: &[SkillSpec],
        receipt: &mut ProvisionReceipt,
    ) -> Result<(), AiError> {
        for skill in skills {
            let dir_name = namespaced_skill_dir(namespace, &skill.name);
            let skill_dir = skills_root.join(dir_name);
            Self::sync_one(&skill_dir, skill, receipt)?;
        }
        Ok(())
    }

    fn sync_one(
        skill_dir: &Path,
        skill: &SkillSpec,
        receipt: &mut ProvisionReceipt,
    ) -> Result<(), AiError> {
        let mut desired: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
        desired.insert(
            PathBuf::from("SKILL.md"),
            render_skill_markdown(skill).into_bytes(),
        );
        for (rel, body) in &skill.resources {
            let rel_path = validate_resource_rel_path(rel)?;
            desired.insert(rel_path, body.as_bytes().to_vec());
        }

        if skill_dir.is_dir() {
            let mut existing_files = Vec::new();
            collect_files_rel(skill_dir, skill_dir, &mut existing_files)?;
            for rel_path in existing_files {
                if !desired.contains_key(&rel_path) {
                    let full = skill_dir.join(&rel_path);
                    fs::remove_file(&full)?;
                    receipt.removed_paths.push(full);
                }
            }
        }

        for (rel_path, bytes) in desired {
            let dest = skill_dir.join(&rel_path);
            let unchanged =
                fs::read(&dest).is_ok_and(|existing| existing == bytes);
            if !unchanged {
                atomic_write(&dest, &bytes)?;
                receipt.modified_paths.push(dest);
            }
        }

        Ok(())
    }
}

fn collect_files_rel(
    base: &Path,
    dir: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<(), AiError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_rel(base, &path, out)?;
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

fn render_skill_markdown(skill: &SkillSpec) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    let _ = writeln!(out, "name: {}", skill.name);
    let _ = writeln!(out, "description: {}", skill.description);
    if !skill.allowed_tools.is_empty() {
        let _ =
            writeln!(out, "allowed-tools: {}", skill.allowed_tools.join(", "));
    }
    out.push_str("---\n\n");
    out.push_str(&skill.body);
    if !skill.body.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn atomic_write(dest: &Path, bytes: &[u8]) -> Result<(), AiError> {
    let parent = dest.parent().ok_or_else(|| {
        AiError::Provision(format!(
            "cannot determine parent directory for `{}`",
            dest.display()
        ))
    })?;
    fs::create_dir_all(parent)?;

    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(AiError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(AiError::Io(err));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{
        EnvProvisioner, ProvisionBundle, ProvisionStatus, ProvisionTarget,
    };
    use crate::error::AiError;
    use crate::registry::AiRegistry;
    use crate::types::{McpServerSpec, SkillSpec};

    #[test]
    fn validates_identifiers_and_unknown_specs() {
        let home = TempDir::new().unwrap();
        let reg = AiRegistry::with_builtins().build();
        let target =
            ProvisionTarget::cli("claude").with_home_override(home.path());

        for bad in ["", "   ", " lead", ".", "../x", "a/b", "a\\b", "bad\0ns"] {
            let bundle = ProvisionBundle::new(bad);
            let err =
                EnvProvisioner::provision(&reg, &target, &bundle).unwrap_err();
            assert!(matches!(err, AiError::InvalidConfig(_)));
            let unprov_err =
                EnvProvisioner::unprovision(&reg, &target, bad).unwrap_err();
            assert!(matches!(unprov_err, AiError::InvalidConfig(_)));
        }

        let bad_mcp = ProvisionBundle::new("ns").with_mcp_server(
            McpServerSpec::stdio("bad..name", "cmd", Vec::<String>::new()),
        );
        assert!(matches!(
            EnvProvisioner::check_provision(&reg, &target, &bad_mcp),
            Err(AiError::InvalidConfig(_))
        ));

        let mut bad_res_skill = SkillSpec::inline("good", "desc", "body");
        bad_res_skill
            .resources
            .push(("../escape.txt".into(), "x".into()));
        let bad_skill_bundle =
            ProvisionBundle::new("ns").with_skill(bad_res_skill);
        assert!(matches!(
            EnvProvisioner::provision(&reg, &target, &bad_skill_bundle),
            Err(AiError::InvalidConfig(_))
        ));

        let unknown = ProvisionTarget::acp("nonexistent-acp")
            .with_home_override(home.path());
        assert!(matches!(
            EnvProvisioner::check_provision(
                &reg,
                &unknown,
                &ProvisionBundle::new("ns")
            ),
            Err(AiError::UnknownSpec(_))
        ));
    }

    #[test]
    fn standard_json_idempotent_reconcile_and_unprovision() {
        let home = TempDir::new().unwrap();
        let reg = AiRegistry::with_builtins().build();
        let target =
            ProvisionTarget::cli("claude").with_home_override(home.path());

        let claude_json = home.path().join(".claude.json");
        fs::write(
            &claude_json,
            r#"{"mcpServers":{"user":{"command":"u"}},"theme":"light"}"#,
        )
        .unwrap();

        let b1 = ProvisionBundle::new("app")
            .with_mcp_server(McpServerSpec::stdio("s1", "bin1", ["--a"]))
            .with_mcp_server(McpServerSpec::http("s2", "https://x.test/mcp"))
            .with_skill(SkillSpec::inline("sk1", "desc", "body1"));

        assert_eq!(
            EnvProvisioner::check_provision(&reg, &target, &b1).unwrap(),
            ProvisionStatus::Missing
        );

        let r1 = EnvProvisioner::provision(&reg, &target, &b1).unwrap();
        assert!(!r1.skipped_unchanged);
        assert_ne!(r1.modified_paths.len(), 0);
        assert_eq!(
            EnvProvisioner::check_provision(&reg, &target, &b1).unwrap(),
            ProvisionStatus::Ready
        );

        let r2 = EnvProvisioner::provision(&reg, &target, &b1).unwrap();
        assert!(r2.skipped_unchanged);
        assert_eq!(r2.modified_paths.len(), 0);

        // External removal of skill file marks status Outdated.
        let sk1_md = home
            .path()
            .join(".claude")
            .join("skills")
            .join("app-sk1")
            .join("SKILL.md");
        fs::remove_file(&sk1_md).unwrap();
        assert_eq!(
            EnvProvisioner::check_provision(&reg, &target, &b1).unwrap(),
            ProvisionStatus::Outdated
        );

        // Reconcile to b2 removes s2 and sk1, keeps user key.
        let b2 = ProvisionBundle::new("app")
            .with_mcp_server(McpServerSpec::stdio("s1", "bin1", ["--b"]))
            .with_skill(SkillSpec::inline("sk2", "desc2", "body2"));
        let r3 = EnvProvisioner::provision(&reg, &target, &b2).unwrap();
        assert!(!r3.skipped_unchanged);
        assert!(!home.path().join(".claude/skills/app-sk1").exists());
        assert!(
            home.path()
                .join(".claude/skills/app-sk2/SKILL.md")
                .is_file()
        );

        let val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&claude_json).unwrap())
                .unwrap();
        assert_eq!(val["theme"], "light");
        assert!(val["mcpServers"]["user"].is_object());
        assert!(val["mcpServers"].get("app__s2").is_none());
        assert!(val["mcpServers"]["app__s1"].is_object());

        let unprov = EnvProvisioner::unprovision(&reg, &target, "app").unwrap();
        assert_ne!(unprov.removed_paths.len(), 0);
        assert_eq!(
            EnvProvisioner::check_provision(&reg, &target, &b2).unwrap(),
            ProvisionStatus::Missing
        );
        let after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&claude_json).unwrap())
                .unwrap();
        assert!(after["mcpServers"]["user"].is_object());
        assert!(after["mcpServers"].get("app__s1").is_none());
    }

    #[test]
    fn codex_toml_and_opencode_and_fallback_targets_work() {
        let home = TempDir::new().unwrap();
        let reg = AiRegistry::with_builtins().build();

        // Codex TOML comment preservation
        let codex_dir = home.path().join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_toml = codex_dir.join("config.toml");
        fs::write(
            &codex_toml,
            "# keep header comment\nmodel = \"o3\"\n\n# keep user srv\n[mcp_servers.mine]\ncommand = \"mine\"\n",
        )
        .unwrap();

        let bundle = ProvisionBundle::new("ns")
            .with_mcp_server(
                McpServerSpec::stdio("tools", "srv", ["--ro"])
                    .with_env("K", "V"),
            )
            .with_mcp_server(
                McpServerSpec::http("remote", "https://mcp.example/http")
                    .with_header("X-Test", "1"),
            )
            .with_skill(SkillSpec::inline("audit", "Audit", "Body"));

        let codex_target =
            ProvisionTarget::cli("codex").with_home_override(home.path());
        EnvProvisioner::provision(&reg, &codex_target, &bundle).unwrap();
        let raw_toml = fs::read_to_string(&codex_toml).unwrap();
        assert!(raw_toml.contains("# keep header comment"));
        assert!(raw_toml.contains("# keep user srv"));
        let doc: toml_edit::DocumentMut = raw_toml.parse().unwrap();
        assert_eq!(
            doc["mcp_servers"]["ns__tools"]["command"].as_str(),
            Some("srv")
        );
        assert_eq!(
            doc["mcp_servers"]["ns__remote"]["url"].as_str(),
            Some("https://mcp.example/http")
        );

        EnvProvisioner::unprovision(&reg, &codex_target, "ns").unwrap();
        let raw_after = fs::read_to_string(&codex_toml).unwrap();
        assert!(raw_after.contains("# keep user srv"));
        let doc_after: toml_edit::DocumentMut = raw_after.parse().unwrap();
        assert!(doc_after["mcp_servers"].get("mine").is_some());
        assert!(doc_after["mcp_servers"].get("ns__tools").is_none());

        // Fallback CLI (`goose`) warns on MCP servers and still installs skills
        let goose_target =
            ProvisionTarget::cli("goose").with_home_override(home.path());
        let goose_receipt =
            EnvProvisioner::provision(&reg, &goose_target, &bundle).unwrap();
        assert_ne!(goose_receipt.warnings.len(), 0);
        assert!(
            home.path()
                .join(".goose/skills/ns-audit/SKILL.md")
                .is_file()
        );

        // OpenCode remote & local schemas
        let oc_target =
            ProvisionTarget::cli("opencode").with_home_override(home.path());
        EnvProvisioner::provision(&reg, &oc_target, &bundle).unwrap();
        let oc_cfg: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(
                home.path().join(".config/opencode/opencode.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(oc_cfg["mcp"]["ns__tools"]["type"], "local");
        assert_eq!(oc_cfg["mcp"]["ns__tools"]["command"][0], "srv");
        assert_eq!(oc_cfg["mcp"]["ns__remote"]["type"], "remote");
    }

    #[test]
    fn project_agents_and_alias_targets_map_to_expected_paths() {
        let home = TempDir::new().unwrap();
        let project = TempDir::new().unwrap();
        let reg = AiRegistry::with_builtins().build();
        let bundle = ProvisionBundle::new("ns")
            .with_mcp_server(McpServerSpec::stdio(
                "t",
                "c",
                Vec::<String>::new(),
            ))
            .with_skill(SkillSpec::inline("s", "d", "b"));

        for (target, expected_mcp) in [
            (
                ProvisionTarget::acp("workbuddy")
                    .with_home_override(home.path()),
                home.path().join(".codebuddy/settings.json"),
            ),
            (
                ProvisionTarget::cli("qodercli")
                    .with_home_override(home.path()),
                home.path().join(".qoder/settings.json"),
            ),
            (
                ProvisionTarget::cli("traecli").with_home_override(home.path()),
                home.path().join(".trae/settings.json"),
            ),
            (
                ProvisionTarget::cli("agy").with_home_override(home.path()),
                home.path().join(".gemini/antigravity/mcp_config.json"),
            ),
            (
                ProvisionTarget::cli("kiro").with_home_override(home.path()),
                home.path().join(".kiro/settings/mcp.json"),
            ),
            (
                ProvisionTarget::project_agents(project.path())
                    .with_home_override(home.path()),
                project.path().join(".mcp.json"),
            ),
        ] {
            EnvProvisioner::provision(&reg, &target, &bundle).unwrap();
            assert!(
                expected_mcp.is_file(),
                "expected {}",
                expected_mcp.display()
            );
            assert_eq!(
                EnvProvisioner::check_provision(&reg, &target, &bundle)
                    .unwrap(),
                ProvisionStatus::Ready
            );
        }
    }

    #[test]
    fn unprovision_prefix_namespace_does_not_clobber_sibling_namespace() {
        let home = TempDir::new().unwrap();
        let reg = AiRegistry::with_builtins().build();

        for target in [
            ProvisionTarget::cli("claude").with_home_override(home.path()),
            ProvisionTarget::cli("codex").with_home_override(home.path()),
        ] {
            let b_app = ProvisionBundle::new("app").with_mcp_server(
                McpServerSpec::stdio("s1", "/usr/bin/s1", Vec::<String>::new()),
            );
            let b_sub = ProvisionBundle::new("app__sub").with_mcp_server(
                McpServerSpec::stdio("s2", "/usr/bin/s2", Vec::<String>::new()),
            );

            EnvProvisioner::provision(&reg, &target, &b_app).unwrap();
            EnvProvisioner::provision(&reg, &target, &b_sub).unwrap();
            EnvProvisioner::unprovision(&reg, &target, "app").unwrap();

            assert_eq!(
                EnvProvisioner::check_provision(&reg, &target, &b_sub).unwrap(),
                ProvisionStatus::Ready
            );

            // Also verify fallback mode (when `app`'s manifest is absent)
            // still preserves `app__sub`'s keys.
            EnvProvisioner::provision(&reg, &target, &b_app).unwrap();
            let app_manifest =
                home.path().join(".ai-dock/manifests").join(format!(
                    "{}-app.json",
                    match target.kind {
                        super::ProvisionTargetKind::Cli(ref id) =>
                            format!("cli-{id}"),
                        _ => unreachable!(),
                    }
                ));
            fs::remove_file(&app_manifest).unwrap();
            EnvProvisioner::unprovision(&reg, &target, "app").unwrap();
            assert_eq!(
                EnvProvisioner::check_provision(&reg, &target, &b_sub).unwrap(),
                ProvisionStatus::Ready
            );
        }
    }
}
