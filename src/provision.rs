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
    App(String),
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

    /// Targets a desktop application without a standalone CLI binary (e.g.
    /// `"workbuddy"`).
    pub fn app(app_id: impl Into<String>) -> Self {
        Self {
            kind: ProvisionTargetKind::App(app_id.into()),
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

        let mut warnings = resolved.extra_warnings.clone();
        if resolved.mcp.is_none() && !bundle.mcp_servers.is_empty() {
            warnings.push(format!(
                "target `{}` has no standardized local MCP config file; {} MCP server(s) skipped",
                resolved.display_label,
                bundle.mcp_servers.len()
            ));
        }
        if resolved.skills_dir.is_none() && !bundle.skills.is_empty() {
            warnings.push(format!(
                "target `{}` has no standardized local skills directory; {} skill(s) skipped",
                resolved.display_label,
                bundle.skills.len()
            ));
        }

        let existing_manifest = read_manifest(&resolved.manifest_path);
        if let Some(ref manifest) = existing_manifest
            && manifest.version == MANIFEST_VERSION
            && manifest.digest_sha256 == digest
            && manifest.app_namespace == bundle.app_namespace
            && manifest.target_key == resolved.target_key
            && artifacts_present_on_disk(&resolved, bundle)?
        {
            return Ok(ProvisionReceipt {
                skipped_unchanged: true,
                warnings,
                ..Default::default()
            });
        }

        let mut receipt = ProvisionReceipt {
            warnings,
            ..Default::default()
        };

        let desired_mcp_keys: Vec<String> = bundle
            .mcp_servers
            .iter()
            .map(|s| namespaced_mcp_key(&bundle.app_namespace, s.name()))
            .collect();
        let desired_mcp_set: BTreeSet<&str> =
            desired_mcp_keys.iter().map(String::as_str).collect();

        let prev_mcp_keys: Vec<String> = existing_manifest
            .as_ref()
            .map_or_default(|m| m.mcp_keys.clone());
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

        let desired_skill_dirs: Vec<String> = if resolved.skills_dir.is_some() {
            bundle
                .skills
                .iter()
                .map(|s| namespaced_skill_dir(&bundle.app_namespace, &s.name))
                .collect()
        } else {
            Vec::new()
        };
        let desired_skill_set: BTreeSet<&str> =
            desired_skill_dirs.iter().map(String::as_str).collect();

        if let Some(ref skills_dir) = resolved.skills_dir {
            if let Some(ref prev) = existing_manifest {
                for old_dir_name in &prev.skill_dirs {
                    if !desired_skill_set.contains(old_dir_name.as_str()) {
                        let old_path = skills_dir.join(old_dir_name);
                        if old_path.exists() {
                            fs::remove_dir_all(&old_path)?;
                            receipt.removed_paths.push(old_path);
                        }
                    }
                }
            }

            SkillDirSyncAdapter::sync_all(
                skills_dir,
                &bundle.app_namespace,
                &bundle.skills,
                &mut receipt,
            )?;
        }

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

        if let Some(ref manifest) = existing_manifest
            && let Some(ref skills_dir) = manifest.skills_dir
        {
            for dir_name in &manifest.skill_dirs {
                let dir_path = skills_dir.join(dir_name);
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
    TypedStdioJson,
    UrlOnlyHttpJson,
    HttpUrlJson,
    ClineJson,
    CopilotJson,
    AmpJson,
    OpenCodeV2Json,
    CodexToml,
    VibeToml,
    GooseYaml,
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
    skills_dir: Option<PathBuf>,
    manifest_path: PathBuf,
    extra_warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProvisionManifest {
    version: u32,
    target_key: String,
    app_namespace: String,
    digest_sha256: String,
    mcp_config_path: Option<PathBuf>,
    mcp_keys: Vec<String>,
    #[serde(default)]
    skills_dir: Option<PathBuf>,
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

fn canonical_provision_id(requested: &str, spec_id: &str) -> String {
    if requested.trim().eq_ignore_ascii_case("workbuddy") {
        return "workbuddy".to_owned();
    }
    match spec_id.trim().to_ascii_lowercase().as_str() {
        "workbuddy" | "codebuddy" => "codebuddy".to_owned(),
        "traecli" | "trae" => "trae".to_owned(),
        "qodercli" | "qoder" => "qoder".to_owned(),
        other => other.to_owned(),
    }
}

fn map_tool_paths(
    home: &Path,
    has_home_override: bool,
    canonical_id: &str,
) -> (Option<McpTargetSpec>, Option<PathBuf>, Vec<String>) {
    match canonical_id {
        "claude" => (
            Some(McpTargetSpec {
                path: home.join(".claude.json"),
                format: McpFormat::StandardJson,
            }),
            Some(home.join(".claude").join("skills")),
            Vec::new(),
        ),
        "codex" => (
            Some(McpTargetSpec {
                path: home.join(".codex").join("config.toml"),
                format: McpFormat::CodexToml,
            }),
            Some(home.join(".codex").join("skills")),
            Vec::new(),
        ),
        "opencode" => {
            let oc_dir = home.join(".config").join("opencode");
            let jsonc_path = oc_dir.join("opencode.jsonc");
            let json_path = oc_dir.join("opencode.json");
            let mcp_path = if jsonc_path.exists() && !json_path.exists() {
                jsonc_path
            } else {
                json_path
            };
            (
                Some(McpTargetSpec {
                    path: mcp_path,
                    format: McpFormat::OpenCodeV2Json,
                }),
                Some(oc_dir.join("skills")),
                Vec::new(),
            )
        }
        "gemini" => (
            Some(McpTargetSpec {
                path: home.join(".gemini").join("settings.json"),
                format: McpFormat::HttpUrlJson,
            }),
            Some(home.join(".gemini").join("skills")),
            Vec::new(),
        ),
        "qwen" => (
            Some(McpTargetSpec {
                path: home.join(".qwen").join("settings.json"),
                format: McpFormat::HttpUrlJson,
            }),
            Some(home.join(".qwen").join("skills")),
            Vec::new(),
        ),
        "codebuddy" => (
            Some(McpTargetSpec {
                path: home.join(".codebuddy").join(".mcp.json"),
                format: McpFormat::StandardJson,
            }),
            Some(home.join(".codebuddy").join("skills")),
            Vec::new(),
        ),
        "workbuddy" => (
            Some(McpTargetSpec {
                path: home.join(".workbuddy").join("mcp.json"),
                format: McpFormat::StandardJson,
            }),
            Some(home.join(".workbuddy").join("skills")),
            Vec::new(),
        ),
        "trae" => (
            Some(McpTargetSpec {
                path: home.join(".trae").join("traecli.toml"),
                format: McpFormat::CodexToml,
            }),
            Some(home.join(".trae").join("skills")),
            Vec::new(),
        ),
        "kimi" => (
            Some(McpTargetSpec {
                path: home.join(".kimi-code").join("mcp.json"),
                format: McpFormat::UrlOnlyHttpJson,
            }),
            Some(home.join(".kimi-code").join("skills")),
            Vec::new(),
        ),
        "qoder" => (
            Some(McpTargetSpec {
                path: home.join(".qoder").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            Some(home.join(".qoder").join("skills")),
            Vec::new(),
        ),
        "iflow" => (
            Some(McpTargetSpec {
                path: home.join(".iflow").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            Some(home.join(".iflow").join("skills")),
            vec![
                "target `iflow` reached end-of-life on 2026-04-17; consider migrating to `qoder`"
                    .to_owned(),
            ],
        ),
        "agy" => (
            Some(McpTargetSpec {
                path: home
                    .join(".gemini")
                    .join("config")
                    .join("mcp_config.json"),
                format: McpFormat::UrlOnlyHttpJson,
            }),
            Some(home.join(".gemini").join("config").join("skills")),
            Vec::new(),
        ),
        "cursor" => (
            Some(McpTargetSpec {
                path: home.join(".cursor").join("mcp.json"),
                format: McpFormat::UrlOnlyHttpJson,
            }),
            Some(home.join(".cursor").join("skills")),
            Vec::new(),
        ),
        "copilot" => (
            Some(McpTargetSpec {
                path: home.join(".copilot").join("mcp-config.json"),
                format: McpFormat::CopilotJson,
            }),
            Some(home.join(".copilot").join("skills")),
            Vec::new(),
        ),
        "cline" => (
            Some(McpTargetSpec {
                path: home
                    .join(".cline")
                    .join("data")
                    .join("settings")
                    .join("cline_mcp_settings.json"),
                format: McpFormat::ClineJson,
            }),
            Some(home.join(".cline").join("skills")),
            Vec::new(),
        ),
        "kiro" => (
            Some(McpTargetSpec {
                path: home.join(".kiro").join("settings").join("mcp.json"),
                format: McpFormat::UrlOnlyHttpJson,
            }),
            Some(home.join(".kiro").join("skills")),
            Vec::new(),
        ),
        "pi" => (
            Some(McpTargetSpec {
                path: home.join(".pi").join("agent").join("mcp.json"),
                format: McpFormat::UrlOnlyHttpJson,
            }),
            Some(home.join(".pi").join("agent").join("skills")),
            Vec::new(),
        ),
        "droid" => (
            Some(McpTargetSpec {
                path: home.join(".factory").join("mcp.json"),
                format: McpFormat::TypedStdioJson,
            }),
            Some(home.join(".factory").join("skills")),
            Vec::new(),
        ),
        "auggie" => (
            Some(McpTargetSpec {
                path: home.join(".augment").join("settings.json"),
                format: McpFormat::StandardJson,
            }),
            Some(home.join(".augment").join("skills")),
            Vec::new(),
        ),
        "amp" => (
            Some(McpTargetSpec {
                path: home.join(".config").join("amp").join("settings.json"),
                format: McpFormat::AmpJson,
            }),
            Some(home.join(".config").join("agents").join("skills")),
            Vec::new(),
        ),
        "goose" => {
            let cfg_path = if cfg!(windows) {
                let app_data = if has_home_override {
                    home.join("AppData").join("Roaming")
                } else {
                    std::env::var_os("APPDATA").map_or_else(
                        || home.join("AppData").join("Roaming"),
                        PathBuf::from,
                    )
                };
                app_data
                    .join("Block")
                    .join("goose")
                    .join("config")
                    .join("config.yaml")
            } else {
                home.join(".config").join("goose").join("config.yaml")
            };
            (
                Some(McpTargetSpec {
                    path: cfg_path,
                    format: McpFormat::GooseYaml,
                }),
                Some(home.join(".agents").join("skills")),
                Vec::new(),
            )
        }
        "vibe" => (
            Some(McpTargetSpec {
                path: home.join(".vibe").join("config.toml"),
                format: McpFormat::VibeToml,
            }),
            Some(home.join(".vibe").join("skills")),
            Vec::new(),
        ),
        "aider" => (None, None, Vec::new()),
        other => (
            None,
            Some(home.join(format!(".{other}")).join("skills")),
            Vec::new(),
        ),
    }
}

fn resolve_target(
    registry: &AiRegistry,
    target: &ProvisionTarget,
    app_namespace: &str,
) -> Result<ResolvedTarget, AiError> {
    let has_home_override = target.home_override.is_some();
    match &target.kind {
        ProvisionTargetKind::Cli(id) => {
            let spec = registry
                .cli_spec(id)
                .ok_or_else(|| AiError::UnknownSpec(id.clone()))?;
            let canonical = canonical_provision_id(id, &spec.id);
            let home = resolve_home(target)?;
            let target_key = format!("cli-{canonical}");
            let (mcp, skills_dir, extra_warnings) =
                map_tool_paths(&home, has_home_override, &canonical);
            let manifest_path =
                manifest_file_path(&home, &target_key, app_namespace);
            Ok(ResolvedTarget {
                target_key,
                display_label: format!("cli:{canonical}"),
                mcp,
                skills_dir,
                manifest_path,
                extra_warnings,
            })
        }
        ProvisionTargetKind::Acp(id) => {
            let spec = registry
                .acp_spec(id)
                .ok_or_else(|| AiError::UnknownSpec(id.clone()))?;
            let canonical = canonical_provision_id(id, &spec.id);
            let home = resolve_home(target)?;
            let target_key = format!("acp-{canonical}");
            let (mcp, skills_dir, extra_warnings) =
                map_tool_paths(&home, has_home_override, &canonical);
            let manifest_path =
                manifest_file_path(&home, &target_key, app_namespace);
            Ok(ResolvedTarget {
                target_key,
                display_label: format!("acp:{canonical}"),
                mcp,
                skills_dir,
                manifest_path,
                extra_warnings,
            })
        }
        ProvisionTargetKind::App(id) => {
            let canonical = id.trim().to_ascii_lowercase();
            if canonical != "workbuddy" {
                return Err(AiError::UnknownSpec(id.clone()));
            }
            let home = resolve_home(target)?;
            let target_key = format!("app-{canonical}");
            let (mcp, skills_dir, extra_warnings) =
                map_tool_paths(&home, has_home_override, &canonical);
            let manifest_path =
                manifest_file_path(&home, &target_key, app_namespace);
            Ok(ResolvedTarget {
                target_key,
                display_label: format!("app:{canonical}"),
                mcp,
                skills_dir,
                manifest_path,
                extra_warnings,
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
                skills_dir: Some(home.join(".agents").join("skills")),
                manifest_path,
                extra_warnings: Vec::new(),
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
                skills_dir: Some(root.join(".agents").join("skills")),
                manifest_path,
                extra_warnings: Vec::new(),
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
    let prefix = format!("{app_namespace}-");
    if skill_name == app_namespace || skill_name.starts_with(&prefix) {
        skill_name.to_owned()
    } else {
        format!("{prefix}{skill_name}")
    }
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
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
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

    if let Some(ref skills_dir) = resolved.skills_dir {
        for skill in &bundle.skills {
            let dir_name =
                namespaced_skill_dir(&bundle.app_namespace, &skill.name);
            let skill_dir = skills_dir.join(dir_name);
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
            McpFormat::StandardJson => Box::new(JsonMcpAdapter {
                container_path: &["mcpServers"],
                encode: standard_json_server_value,
            }),
            McpFormat::TypedStdioJson => Box::new(JsonMcpAdapter {
                container_path: &["mcpServers"],
                encode: typed_stdio_json_server_value,
            }),
            McpFormat::UrlOnlyHttpJson => Box::new(JsonMcpAdapter {
                container_path: &["mcpServers"],
                encode: url_only_http_json_server_value,
            }),
            McpFormat::HttpUrlJson => Box::new(JsonMcpAdapter {
                container_path: &["mcpServers"],
                encode: http_url_json_server_value,
            }),
            McpFormat::ClineJson => Box::new(JsonMcpAdapter {
                container_path: &["mcpServers"],
                encode: cline_json_server_value,
            }),
            McpFormat::CopilotJson => Box::new(JsonMcpAdapter {
                container_path: &["mcpServers"],
                encode: copilot_json_server_value,
            }),
            McpFormat::AmpJson => Box::new(JsonMcpAdapter {
                container_path: &["amp.mcpServers"],
                encode: url_only_http_json_server_value,
            }),
            McpFormat::OpenCodeV2Json => Box::new(JsonMcpAdapter {
                container_path: &["mcp", "servers"],
                encode: opencode_v2_json_server_value,
            }),
            McpFormat::CodexToml => Box::new(CodexTomlMcpAdapter),
            McpFormat::VibeToml => Box::new(VibeTomlMcpAdapter),
            McpFormat::GooseYaml => Box::new(GooseYamlMcpAdapter),
        }
    }
}

struct JsonMcpAdapter {
    container_path: &'static [&'static str],
    encode: fn(&McpServerSpec) -> serde_json::Value,
}

impl McpConfigAdapter for JsonMcpAdapter {
    fn has_keys(&self, path: &Path, keys: &[String]) -> Result<bool, AiError> {
        json_has_keys(path, self.container_path, keys)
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
            self.container_path,
            namespace,
            servers,
            stale_keys,
            self.encode,
        )
    }

    fn remove_keys(
        &self,
        path: &Path,
        recorded_keys: &[String],
        fallback_prefix: Option<(&str, &BTreeSet<String>)>,
    ) -> Result<bool, AiError> {
        remove_json_mcp_keys(
            path,
            self.container_path,
            recorded_keys,
            fallback_prefix,
        )
    }
}

/// Strips JSONC `//` line comments, `/* ... */` block comments, and trailing
/// commas outside double-quoted string literals.
fn strip_jsonc(raw: &str) -> Result<String, AiError> {
    let bytes = raw.as_bytes();
    let mut no_comments = String::with_capacity(raw.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        let ch = raw[i..].chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();

        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch_len;
            continue;
        }

        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
            i += ch_len;
            continue;
        }

        if ch == '/'
            && let Some(&next) = bytes.get(i + 1)
        {
            match next {
                b'/' => {
                    i += 2;
                    while bytes.get(i).is_some_and(|&b| b != b'\n') {
                        i += 1;
                    }
                    continue;
                }
                b'*' => {
                    i += 2;
                    let mut closed = false;
                    while let (Some(&cur), Some(&after)) =
                        (bytes.get(i), bytes.get(i + 1))
                    {
                        if cur == b'*' && after == b'/' {
                            i += 2;
                            closed = true;
                            break;
                        }
                        if cur == b'\n' {
                            no_comments.push('\n');
                        }
                        i += 1;
                    }
                    if !closed {
                        return Err(AiError::Provision(
                            "unclosed block comment `/*` in JSONC".to_owned(),
                        ));
                    }
                    continue;
                }
                _ => {}
            }
        }

        no_comments.push(ch);
        i += ch_len;
    }

    // Pass 2: remove trailing commas before `}` or `]` outside strings.
    let nb = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    escaped = false;

    while j < nb.len() {
        let ch = no_comments[j..].chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();

        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            j += ch_len;
            continue;
        }

        if ch == '"' {
            in_string = true;
            out.push(ch);
            j += ch_len;
            continue;
        }

        if ch == ',' {
            let mut k = j + 1;
            while nb.get(k).is_some_and(u8::is_ascii_whitespace) {
                k += 1;
            }
            if matches!(nb.get(k), Some(b'}' | b']')) {
                j += 1;
                continue;
            }
        }

        out.push(ch);
        j += ch_len;
    }

    Ok(out)
}

fn read_json_object(path: &Path) -> Result<Option<serde_json::Value>, AiError> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)?;
    let stripped = strip_jsonc(&raw).map_err(|e| {
        AiError::Provision(format!("invalid JSON in `{}`: {e}", path.display()))
    })?;
    if stripped.trim().is_empty() {
        return Ok(Some(serde_json::Value::Object(serde_json::Map::new())));
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&stripped).map_err(|e| {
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

fn get_nested_json_object<'a>(
    root: &'a serde_json::Value,
    path: &[&str],
) -> Option<&'a serde_json::Map<String, serde_json::Value>> {
    let mut current = root;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_object()
}

fn get_nested_json_object_mut<'a>(
    root: &'a mut serde_json::Value,
    path: &[&str],
    create: bool,
    file_path: &Path,
) -> Result<Option<&'a mut serde_json::Map<String, serde_json::Value>>, AiError>
{
    let mut current = root;
    for key in path {
        let Some(obj) = current.as_object_mut() else {
            return Err(AiError::Provision(format!(
                "expected JSON object while traversing `{key}` in `{}`",
                file_path.display()
            )));
        };
        let next = if create {
            obj.entry((*key).to_owned()).or_insert_with(|| {
                serde_json::Value::Object(serde_json::Map::new())
            })
        } else if let Some(val) = obj.get_mut(*key) {
            val
        } else {
            return Ok(None);
        };
        if !next.is_object() {
            return Err(AiError::Provision(format!(
                "expected `{key}` to be a JSON object in `{}`",
                file_path.display()
            )));
        }
        current = next;
    }
    Ok(current.as_object_mut())
}

fn json_has_keys(
    path: &Path,
    container_path: &[&str],
    keys: &[String],
) -> Result<bool, AiError> {
    let Some(root) = read_json_object(path)? else {
        return Ok(keys.is_empty());
    };
    let Some(container) = get_nested_json_object(&root, container_path) else {
        return Ok(keys.is_empty());
    };
    Ok(keys.iter().all(|k| container.contains_key(k)))
}

fn apply_json_mcp<F>(
    path: &Path,
    container_path: &[&str],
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

    let container =
        get_nested_json_object_mut(&mut root, container_path, true, path)?
            .ok_or_else(|| {
                AiError::Provision(format!(
                    "expected JSON object container in `{}`",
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
    container_path: &[&str],
    recorded_keys: &[String],
    fallback_prefix: Option<(&str, &BTreeSet<String>)>,
) -> Result<bool, AiError> {
    let Some(original) = read_json_object(path)? else {
        return Ok(false);
    };
    let mut root = original.clone();
    let Some(container) =
        get_nested_json_object_mut(&mut root, container_path, false, path)?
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

fn insert_kv_object(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    pairs: &[(String, String)],
) {
    if !pairs.is_empty() {
        let mut map = serde_json::Map::new();
        for (k, v) in pairs {
            map.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        obj.insert(field.to_owned(), serde_json::Value::Object(map));
    }
}

fn insert_stdio_base(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    command: &str,
    args: &[String],
    env: &[(String, String)],
) {
    obj.insert(
        "command".to_owned(),
        serde_json::Value::String(command.to_owned()),
    );
    obj.insert(
        "args".to_owned(),
        serde_json::Value::Array(
            args.iter()
                .map(|a| serde_json::Value::String(a.clone()))
                .collect(),
        ),
    );
    insert_kv_object(obj, "env", env);
}

fn standard_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            insert_stdio_base(&mut obj, command, args, env);
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("http".to_owned()),
            );
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            insert_kv_object(&mut obj, "headers", headers);
        }
    }
    serde_json::Value::Object(obj)
}

fn typed_stdio_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("stdio".to_owned()),
            );
            insert_stdio_base(&mut obj, command, args, env);
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("http".to_owned()),
            );
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            insert_kv_object(&mut obj, "headers", headers);
        }
    }
    serde_json::Value::Object(obj)
}

fn url_only_http_json_server_value(
    server: &McpServerSpec,
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            insert_stdio_base(&mut obj, command, args, env);
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            insert_kv_object(&mut obj, "headers", headers);
        }
    }
    serde_json::Value::Object(obj)
}

fn http_url_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            insert_stdio_base(&mut obj, command, args, env);
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            obj.insert(
                "httpUrl".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            insert_kv_object(&mut obj, "headers", headers);
        }
    }
    serde_json::Value::Object(obj)
}

fn cline_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            insert_stdio_base(&mut obj, command, args, env);
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("streamableHttp".to_owned()),
            );
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            insert_kv_object(&mut obj, "headers", headers);
        }
    }
    serde_json::Value::Object(obj)
}

fn copilot_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("local".to_owned()),
            );
            insert_stdio_base(&mut obj, command, args, env);
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("http".to_owned()),
            );
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            insert_kv_object(&mut obj, "headers", headers);
        }
    }
    obj.insert(
        "tools".to_owned(),
        serde_json::Value::Array(vec![serde_json::Value::String(
            "*".to_owned(),
        )]),
    );
    serde_json::Value::Object(obj)
}

fn opencode_v2_json_server_value(server: &McpServerSpec) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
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
            insert_kv_object(&mut obj, "environment", env);
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String("remote".to_owned()),
            );
            obj.insert(
                "url".to_owned(),
                serde_json::Value::String(url.clone()),
            );
            insert_kv_object(&mut obj, "headers", headers);
        }
    }
    serde_json::Value::Object(obj)
}

struct VibeTomlMcpAdapter;

impl McpConfigAdapter for VibeTomlMcpAdapter {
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
        let Some(item) = doc.get("mcp_servers") else {
            return Ok(keys.is_empty());
        };
        let Some(arr) = item.as_array_of_tables() else {
            if item.as_array().is_some_and(toml_edit::Array::is_empty) {
                return Ok(keys.is_empty());
            }
            return Err(AiError::Provision(format!(
                "expected `[[mcp_servers]]` array of tables in `{}`",
                path.display()
            )));
        };
        let present: BTreeSet<&str> = arr
            .iter()
            .filter_map(|t| t.get("name").and_then(toml_edit::Item::as_str))
            .collect();
        Ok(keys.iter().all(|k| present.contains(k.as_str())))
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

        let mut remove_names: BTreeSet<String> =
            stale_keys.iter().cloned().collect();
        for server in servers {
            remove_names.insert(namespaced_mcp_key(namespace, server.name()));
        }

        let arr = ensure_vibe_mcp_array(&mut doc, path)?;
        let keep_tables: Vec<toml_edit::Table> = arr
            .iter()
            .filter(|tbl| {
                !tbl.get("name")
                    .and_then(toml_edit::Item::as_str)
                    .is_some_and(|n| remove_names.contains(n))
            })
            .cloned()
            .collect();

        arr.clear();
        for tbl in keep_tables {
            arr.push(tbl);
        }
        for server in servers {
            let key = namespaced_mcp_key(namespace, server.name());
            arr.push(vibe_toml_server_table(&key, server));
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

        let Some(item) = doc.get_mut("mcp_servers") else {
            return Ok(false);
        };
        let Some(arr) = item.as_array_of_tables_mut() else {
            if item.as_array().is_some_and(toml_edit::Array::is_empty) {
                return Ok(false);
            }
            return Err(AiError::Provision(format!(
                "expected `[[mcp_servers]]` array of tables in `{}`",
                path.display()
            )));
        };

        let recorded_set: BTreeSet<&str> =
            recorded_keys.iter().map(String::as_str).collect();
        let mut removed = false;
        let mut keep_tables = Vec::new();
        for tbl in arr.iter() {
            let name = tbl
                .get("name")
                .and_then(toml_edit::Item::as_str)
                .unwrap_or("");
            let matches_recorded = recorded_set.contains(name);
            let matches_prefix = fallback_prefix.is_some_and(|(pfx, prot)| {
                name.starts_with(pfx) && !prot.contains(name)
            });
            if matches_recorded || matches_prefix {
                removed = true;
            } else {
                keep_tables.push(tbl.clone());
            }
        }
        if !removed {
            return Ok(false);
        }

        arr.clear();
        for tbl in keep_tables {
            arr.push(tbl);
        }

        let rendered = doc.to_string();
        if rendered == original_raw {
            return Ok(false);
        }
        atomic_write(path, rendered.as_bytes())?;
        Ok(true)
    }
}

fn ensure_vibe_mcp_array<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    path: &Path,
) -> Result<&'a mut toml_edit::ArrayOfTables, AiError> {
    if doc.get("mcp_servers").is_none()
        || doc
            .get("mcp_servers")
            .and_then(toml_edit::Item::as_array)
            .is_some_and(toml_edit::Array::is_empty)
    {
        doc.insert(
            "mcp_servers",
            toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()),
        );
    }
    doc.get_mut("mcp_servers")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .ok_or_else(|| {
            AiError::Provision(format!(
                "expected `[[mcp_servers]]` array of tables in `{}`",
                path.display()
            ))
        })
}

fn vibe_toml_server_table(
    name: &str,
    server: &McpServerSpec,
) -> toml_edit::Table {
    let mut tbl = toml_edit::Table::new();
    tbl.insert("name", toml_edit::value(name));
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            tbl.insert("transport", toml_edit::value("stdio"));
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
            tbl.insert("transport", toml_edit::value("streamable-http"));
            tbl.insert("url", toml_edit::value(url.as_str()));
            if !headers.is_empty() {
                let mut hdr_tbl = toml_edit::InlineTable::new();
                for (k, v) in headers {
                    hdr_tbl
                        .insert(k.as_str(), toml_edit::Value::from(v.as_str()));
                }
                tbl.insert("headers", toml_edit::value(hdr_tbl));
            }
        }
    }
    tbl
}

struct GooseYamlMcpAdapter;

struct GooseExtSection {
    header_idx: usize,
    end_idx: usize,
    child_indent: usize,
    is_empty_inline_map: bool,
    entries: Vec<(String, usize, usize)>,
}

impl McpConfigAdapter for GooseYamlMcpAdapter {
    fn has_keys(&self, path: &Path, keys: &[String]) -> Result<bool, AiError> {
        if !path.exists() {
            return Ok(keys.is_empty());
        }
        let raw = fs::read_to_string(path)?;
        let lines = split_lines_keep_content(&raw);
        validate_goose_yaml(&lines, path)?;
        let Some(section) = parse_goose_extensions_section(&lines, path)?
        else {
            return Ok(keys.is_empty());
        };
        let present: BTreeSet<&str> =
            section.entries.iter().map(|(k, _, _)| k.as_str()).collect();
        Ok(keys.iter().all(|k| present.contains(k.as_str())))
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
        let base_raw = original_raw.as_deref().unwrap_or("");
        let mut lines = split_lines_keep_content(base_raw);
        validate_goose_yaml(&lines, path)?;
        let section_opt = parse_goose_extensions_section(&lines, path)?;

        let mut remove_names: BTreeSet<String> =
            stale_keys.iter().cloned().collect();
        for server in servers {
            remove_names.insert(namespaced_mcp_key(namespace, server.name()));
        }

        let rendered = if let Some(section) = section_opt {
            let mut out: Vec<String> = Vec::new();
            out.extend(lines.iter().take(section.header_idx).cloned());
            if section.is_empty_inline_map && !servers.is_empty() {
                out.push("extensions:".to_owned());
            } else if let Some(header_line) = lines.get(section.header_idx) {
                out.push(header_line.clone());
            }

            let mut cursor = section.header_idx + 1;
            for (name, start, end) in &section.entries {
                if cursor < *start
                    && let Some(slice) = lines.get(cursor..*start)
                {
                    out.extend(slice.iter().cloned());
                }
                if !remove_names.contains(name)
                    && let Some(slice) = lines.get(*start..*end)
                {
                    out.extend(slice.iter().cloned());
                }
                cursor = *end;
            }
            if cursor < section.end_idx
                && let Some(slice) = lines.get(cursor..section.end_idx)
            {
                out.extend(slice.iter().cloned());
            }

            let indent = " ".repeat(section.child_indent);
            for server in servers {
                let key = namespaced_mcp_key(namespace, server.name());
                out.extend(render_goose_extension(&indent, &key, server));
            }
            if let Some(slice) = lines.get(section.end_idx..) {
                out.extend(slice.iter().cloned());
            }
            join_yaml_lines(&out)
        } else {
            if servers.is_empty() {
                return Ok(false);
            }
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.push("extensions:".to_owned());
            for server in servers {
                let key = namespaced_mcp_key(namespace, server.name());
                lines.extend(render_goose_extension("  ", &key, server));
            }
            join_yaml_lines(&lines)
        };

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
        let lines = split_lines_keep_content(&original_raw);
        validate_goose_yaml(&lines, path)?;
        let Some(section) = parse_goose_extensions_section(&lines, path)?
        else {
            return Ok(false);
        };

        let recorded_set: BTreeSet<&str> =
            recorded_keys.iter().map(String::as_str).collect();
        let mut removed = false;
        let mut out: Vec<String> = Vec::new();
        if let Some(slice) = lines.get(..=section.header_idx) {
            out.extend(slice.iter().cloned());
        }

        let mut cursor = section.header_idx + 1;
        for (name, start, end) in &section.entries {
            if cursor < *start
                && let Some(slice) = lines.get(cursor..*start)
            {
                out.extend(slice.iter().cloned());
            }
            let matches_recorded = recorded_set.contains(name.as_str());
            let matches_prefix = fallback_prefix.is_some_and(|(pfx, prot)| {
                name.starts_with(pfx) && !prot.contains(name)
            });
            if matches_recorded || matches_prefix {
                removed = true;
            } else if let Some(slice) = lines.get(*start..*end) {
                out.extend(slice.iter().cloned());
            }
            cursor = *end;
        }
        if !removed {
            return Ok(false);
        }
        if let Some(slice) = lines.get(cursor..) {
            out.extend(slice.iter().cloned());
        }
        let rendered = join_yaml_lines(&out);
        if rendered == original_raw {
            return Ok(false);
        }
        atomic_write(path, rendered.as_bytes())?;
        Ok(true)
    }
}

fn split_lines_keep_content(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.replace("\r\n", "\n")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn join_yaml_lines(lines: &[String]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut s = lines.join("\n");
    s.push('\n');
    s
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

fn validate_goose_yaml(lines: &[String], path: &Path) -> Result<(), AiError> {
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let prefix = &line[..line.len() - line.trim_start().len()];
        if prefix.contains('\t') {
            return Err(AiError::Provision(format!(
                "invalid YAML indentation (tab) at line {} in `{}`",
                idx + 1,
                path.display()
            )));
        }
        if leading_spaces(line) == 0
            && !trimmed.starts_with("---")
            && !trimmed.starts_with("...")
            && !trimmed.contains(':')
        {
            return Err(AiError::Provision(format!(
                "expected YAML mapping at top level line {} in `{}`",
                idx + 1,
                path.display()
            )));
        }
    }
    Ok(())
}

fn parse_yaml_mapping_key(trimmed: &str) -> Option<(String, &str)> {
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("- ")
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut escaped = false;
        let mut end = None;
        for (idx, ch) in rest.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                end = Some(idx);
                break;
            }
        }
        let close = end?;
        let key_lit = &trimmed[..=close + 1];
        let after = rest[close + 1..].trim_start();
        let val = after.strip_prefix(':')?.trim();
        let key = serde_json::from_str::<String>(key_lit).ok()?;
        return Some((key, val));
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let mut chars = rest.char_indices().peekable();
        let mut key = String::new();
        while let Some((idx, ch)) = chars.next() {
            if ch == '\'' {
                if let Some((_, '\'')) = chars.peek() {
                    let _ = chars.next();
                    key.push('\'');
                } else {
                    let after = rest[idx + 1..].trim_start();
                    let val = after.strip_prefix(':')?.trim();
                    return Some((key, val));
                }
            } else {
                key.push(ch);
            }
        }
        return None;
    }
    let (k, v) = trimmed.split_once(':')?;
    let key = k.trim();
    if key.is_empty() {
        return None;
    }
    Some((key.to_owned(), v.trim()))
}

fn strip_inline_yaml_comment(val: &str) -> &str {
    let trimmed = val.trim();
    if let Some(idx) = trimmed.find(" #") {
        trimmed[..idx].trim()
    } else if trimmed.starts_with('#') {
        ""
    } else {
        trimmed
    }
}

fn parse_goose_extensions_section(
    lines: &[String],
    path: &Path,
) -> Result<Option<GooseExtSection>, AiError> {
    let mut header_idx = None;
    let mut header_val = "";
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if leading_spaces(line) == 0
            && let Some((key, val)) = parse_yaml_mapping_key(trimmed)
            && key == "extensions"
        {
            header_idx = Some(idx);
            header_val = strip_inline_yaml_comment(val);
            break;
        }
    }

    let Some(header_idx) = header_idx else {
        return Ok(None);
    };

    let is_empty_inline_map = match header_val {
        "" | "null" | "~" => false,
        "{}" => true,
        other => {
            return Err(AiError::Provision(format!(
                "expected `extensions` YAML mapping in `{}`, found `{other}`",
                path.display()
            )));
        }
    };

    let mut end_idx = lines.len();
    for (idx, line) in lines.iter().enumerate().skip(header_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if leading_spaces(line) == 0 {
            end_idx = idx;
            break;
        }
    }

    let mut child_indent: Option<usize> = None;
    let mut entries: Vec<(String, usize, usize)> = Vec::new();
    for (idx, line) in
        lines.iter().enumerate().take(end_idx).skip(header_idx + 1)
    {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = leading_spaces(line);
        let target_indent = if let Some(ci) = child_indent {
            ci
        } else {
            if trimmed.starts_with("- ") {
                return Err(AiError::Provision(format!(
                    "expected `extensions` mapping entries in `{}`",
                    path.display()
                )));
            }
            child_indent = Some(indent);
            indent
        };
        if indent == target_indent {
            let Some((key, _)) = parse_yaml_mapping_key(trimmed) else {
                return Err(AiError::Provision(format!(
                    "invalid extension key at line {} in `{}`",
                    idx + 1,
                    path.display()
                )));
            };
            if let Some(prev) = entries.last_mut() {
                prev.2 = idx;
            }
            entries.push((key, idx, end_idx));
        }
    }

    // Trim trailing blank/comment lines before next top-level section from last entry.
    if let Some(last) = entries.last_mut() {
        let mut trimmed_end = last.2;
        while trimmed_end > last.1 + 1
            && let Some(line) =
                trimmed_end.checked_sub(1).and_then(|idx| lines.get(idx))
        {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                trimmed_end -= 1;
            } else {
                break;
            }
        }
        last.2 = trimmed_end;
    }

    Ok(Some(GooseExtSection {
        header_idx,
        end_idx,
        child_indent: child_indent.unwrap_or(2),
        is_empty_inline_map,
        entries,
    }))
}

fn yaml_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned())
}

fn format_yaml_kv_flow_map(pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        return "{}".to_owned();
    }
    let items: Vec<String> = pairs
        .iter()
        .map(|(k, v)| format!("{}: {}", yaml_quote(k), yaml_quote(v)))
        .collect();
    format!("{{ {} }}", items.join(", "))
}

fn render_goose_extension(
    indent: &str,
    key: &str,
    server: &McpServerSpec,
) -> Vec<String> {
    let sub = format!("{indent}  ");
    let mut lines = Vec::new();
    lines.push(format!("{indent}{}:", format_yaml_key(key)));
    lines.push(format!("{sub}name: {}", yaml_quote(key)));
    match server {
        McpServerSpec::Stdio {
            command, args, env, ..
        } => {
            lines.push(format!("{sub}type: stdio"));
            lines.push(format!("{sub}enabled: true"));
            lines.push(format!("{sub}cmd: {}", yaml_quote(command)));
            let args_yaml = if args.is_empty() {
                "[]".to_owned()
            } else {
                let items: Vec<String> =
                    args.iter().map(|a| yaml_quote(a)).collect();
                format!("[{}]", items.join(", "))
            };
            lines.push(format!("{sub}args: {args_yaml}"));
            lines.push(format!("{sub}envs: {}", format_yaml_kv_flow_map(env)));
            lines.push(format!("{sub}env_keys: []"));
            lines.push(format!("{sub}timeout: 300"));
        }
        McpServerSpec::StreamableHttp { url, headers, .. } => {
            lines.push(format!("{sub}type: streamable_http"));
            lines.push(format!("{sub}enabled: true"));
            lines.push(format!("{sub}uri: {}", yaml_quote(url)));
            lines.push(format!(
                "{sub}headers: {}",
                format_yaml_kv_flow_map(headers)
            ));
            lines.push(format!("{sub}env_keys: []"));
            lines.push(format!("{sub}envs: {{}}"));
            lines.push(format!("{sub}timeout: 300"));
        }
    }
    lines
}

fn format_yaml_key(key: &str) -> String {
    let safe = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if safe {
        key.to_owned()
    } else {
        yaml_quote(key)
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
            let skill_dir = skills_root.join(&dir_name);
            Self::sync_one(&skill_dir, &dir_name, skill, receipt)?;
        }
        Ok(())
    }

    fn sync_one(
        skill_dir: &Path,
        dir_name: &str,
        skill: &SkillSpec,
        receipt: &mut ProvisionReceipt,
    ) -> Result<(), AiError> {
        let mut desired: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
        desired.insert(
            PathBuf::from("SKILL.md"),
            render_skill_markdown(dir_name, skill).into_bytes(),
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

fn render_skill_markdown(dir_name: &str, skill: &SkillSpec) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    let _ = writeln!(out, "name: {dir_name}");
    let _ = writeln!(
        out,
        "description: {}",
        format_yaml_scalar(&skill.description)
    );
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

fn format_yaml_scalar(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.contains(':')
        || value.contains('#')
        || value.contains('"')
        || value.contains('\'')
        || value.contains('\n')
        || value.contains('\r')
        || value.contains('\t')
        || value.starts_with([
            ' ', '-', '?', '[', ']', '{', '}', '!', '&', '*', '|', '>', '%',
            '@', '`',
        ])
        || value.ends_with(' ');
    if needs_quotes {
        serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
    } else {
        value.to_owned()
    }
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
    /// `[TC-025]` `[HOLDOUT]` JSONC stripping preserves string literals with
    /// `//`, `/*`, escaped quotes `\"//`, and removes nested trailing commas.
    #[test]
    fn tc_025_strip_jsonc_edge_cases() {
        let input = r#"{
  // top-level line comment
  "url": "https://example.com/a//b/*c*/",
  "escaped": "quote\"//not-a-comment /*still-string*/",
  "backslash_end": "dir\\", // comment after escaped backslash
  "arr": [
    "one", /* block
              comment */
    "two",
  ],
  "nested": {
    "a": 1,
  },
}
"#;
        let stripped = super::strip_jsonc(input).expect("strip_jsonc");
        let parsed: serde_json::Value =
            serde_json::from_str(&stripped).expect("valid JSON after strip");
        assert_eq!(parsed["url"], "https://example.com/a//b/*c*/");
        assert_eq!(
            parsed["escaped"],
            "quote\"//not-a-comment /*still-string*/"
        );
        assert_eq!(parsed["backslash_end"], "dir\\");
        assert_eq!(parsed["arr"], serde_json::json!(["one", "two"]));
        assert_eq!(parsed["nested"]["a"], 1);
    }
}
