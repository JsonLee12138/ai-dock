//! Synchronous blocking facade over [`AiDock`] for non-Tokio UI hosts.

use std::future::Future;
use std::sync::OnceLock;

use tokio::runtime::{Builder, Handle, Runtime};

use crate::cancel::CancelToken;
use crate::detect::{DetectOptions, DetectionReport, LocalDetector};
use crate::dock::AiDock;
use crate::error::AiError;
use crate::provision::{
    EnvProvisioner, ProvisionBundle, ProvisionReceipt, ProvisionStatus,
    ProvisionTarget,
};
use crate::registry::AiRegistry;
use crate::types::{
    AcpAuthStatus, ConnectionResult, ModelDiscoveryResult, ModelSpeedResult,
    ProbeOptions, ProviderProfile, TaskDispatch, TaskResult,
};

static SHARED_RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

fn shared_runtime() -> Result<&'static Runtime, AiError> {
    let entry = SHARED_RUNTIME.get_or_init(|| {
        #[cfg(feature = "adk")]
        adk_core::ensure_crypto_provider();
        Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ai-dock-rt")
            .enable_all()
            .build()
            .map_err(|err| format!("failed to initialize Tokio runtime: {err}"))
    });
    entry.as_ref().map_err(|msg| AiError::Runtime(msg.clone()))
}

/// Synchronous wrapper around [`AiDock`] backed by a shared `OnceLock` Tokio
/// runtime.
#[derive(Clone, Debug)]
pub struct BlockingAiDock {
    inner: AiDock,
}

impl BlockingAiDock {
    /// Initializes a [`BlockingAiDock`] and warms the shared Tokio runtime.
    pub fn new(registry: AiRegistry) -> Result<Self, AiError> {
        #[cfg(feature = "adk")]
        adk_core::ensure_crypto_provider();
        let _rt = shared_runtime()?;
        Ok(Self {
            inner: AiDock::new(registry)?,
        })
    }

    /// Returns a reference to the underlying [`AiRegistry`].
    pub const fn registry(&self) -> &AiRegistry {
        self.inner.registry()
    }

    /// Synchronously probes all registered CLI tools on the local machine.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "matches AiDock::detect_cli_tools by-value signature"
    )]
    pub fn detect_cli_tools(
        &self,
        opts: DetectOptions,
    ) -> Vec<DetectionReport> {
        LocalDetector::detect_cli_tools(self.inner.registry(), &opts)
    }

    /// Synchronously probes all registered ACP agents on the local machine.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "matches AiDock::detect_acp_agents by-value signature"
    )]
    pub fn detect_acp_agents(
        &self,
        opts: DetectOptions,
    ) -> Vec<DetectionReport> {
        LocalDetector::detect_acp_agents(self.inner.registry(), &opts)
    }

    /// Synchronously checks whether a [`ProvisionBundle`] is synchronized.
    pub fn check_provision(
        &self,
        target: &ProvisionTarget,
        bundle: &ProvisionBundle,
    ) -> Result<ProvisionStatus, AiError> {
        EnvProvisioner::check_provision(self.inner.registry(), target, bundle)
    }

    /// Synchronously synchronizes MCP servers and skills into `target`.
    pub fn provision(
        &self,
        target: &ProvisionTarget,
        bundle: &ProvisionBundle,
    ) -> Result<ProvisionReceipt, AiError> {
        EnvProvisioner::provision(self.inner.registry(), target, bundle)
    }

    /// Synchronously removes all artifacts provisioned under `app_namespace`.
    pub fn unprovision(
        &self,
        target: &ProvisionTarget,
        app_namespace: &str,
    ) -> Result<ProvisionReceipt, AiError> {
        EnvProvisioner::unprovision(
            self.inner.registry(),
            target,
            app_namespace,
        )
    }

    /// Synchronously tests connectivity to the specified [`ProviderProfile`].
    pub fn test_connection(
        &self,
        profile: &ProviderProfile,
    ) -> Result<ConnectionResult, AiError> {
        Self::block_on(self.inner.test_connection(profile))
    }

    /// Synchronously tests connectivity to the specified [`ProviderProfile`]
    /// with custom timeout and cancellation options.
    pub fn test_connection_with_options(
        &self,
        profile: &ProviderProfile,
        opts: ProbeOptions,
    ) -> Result<ConnectionResult, AiError> {
        Self::block_on(self.inner.test_connection_with_options(profile, opts))
    }

    /// Synchronously discovers available models for [`ProviderProfile`].
    pub fn discover_models(
        &self,
        profile: &ProviderProfile,
    ) -> Result<ModelDiscoveryResult, AiError> {
        Self::block_on(self.inner.discover_models(profile))
    }

    /// Synchronously discovers available models for [`ProviderProfile`] with
    /// custom timeout and cancellation options.
    pub fn discover_models_with_options(
        &self,
        profile: &ProviderProfile,
        opts: ProbeOptions,
    ) -> Result<ModelDiscoveryResult, AiError> {
        Self::block_on(self.inner.discover_models_with_options(profile, opts))
    }

    /// Synchronously probes ACP `initialize` capabilities, `authMethods`, and
    /// session readiness.
    pub fn probe_acp_auth(
        &self,
        profile: &ProviderProfile,
        opts: ProbeOptions,
    ) -> Result<AcpAuthStatus, AiError> {
        Self::block_on(self.inner.probe_acp_auth(profile, opts))
    }

    /// Synchronously executes ACP `authenticate` for `method_id` and verifies
    /// `session/new`.
    pub fn authenticate_acp(
        &self,
        profile: &ProviderProfile,
        method_id: &str,
        opts: ProbeOptions,
    ) -> Result<AcpAuthStatus, AiError> {
        Self::block_on(self.inner.authenticate_acp(profile, method_id, opts))
    }

    /// Synchronously benchmarks a list of models concurrently.
    pub fn benchmark_models<F>(
        &self,
        profile: &ProviderProfile,
        models: &[String],
        concurrency: usize,
        cancel: Option<&CancelToken>,
        on_progress: F,
    ) -> Vec<ModelSpeedResult>
    where
        F: Fn(&ModelSpeedResult) + Send + Sync,
    {
        Self::block_on_infallible(self.inner.benchmark_models(
            profile,
            models,
            concurrency,
            cancel,
            on_progress,
        ))
        .unwrap_or_default()
    }

    /// Synchronously dispatches an isolated task to `profile`.
    pub fn dispatch(
        &self,
        profile: &ProviderProfile,
        task: TaskDispatch,
    ) -> Result<TaskResult, AiError> {
        Self::block_on(self.inner.dispatch(profile, task))
    }

    /// Synchronously closes and reaps a pooled persistent session.
    pub fn close_persistent_session(
        &self,
        session_key: &str,
    ) -> Result<(), AiError> {
        Self::block_on(self.inner.close_persistent_session(session_key))
    }

    fn block_on<F, T>(fut: F) -> Result<T, AiError>
    where
        F: Future<Output = Result<T, AiError>> + Send,
        T: Send,
    {
        let rt = shared_runtime()?;
        if Handle::try_current().is_ok() {
            // Avoid nested-runtime panics when invoked from inside a Tokio task.
            return std::thread::scope(|scope| {
                scope.spawn(move || rt.block_on(fut)).join().unwrap_or_else(
                    |_| {
                        Err(AiError::Runtime(
                            "blocking ai-dock worker thread panicked".into(),
                        ))
                    },
                )
            });
        }
        rt.block_on(fut)
    }

    fn block_on_infallible<F, T>(fut: F) -> Result<T, AiError>
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        let rt = shared_runtime()?;
        if Handle::try_current().is_ok() {
            return std::thread::scope(|scope| {
                scope.spawn(move || rt.block_on(fut)).join().map_err(|_| {
                    AiError::Runtime(
                        "blocking ai-dock worker thread panicked".into(),
                    )
                })
            });
        }
        Ok(rt.block_on(fut))
    }
}
