//! Serverless GCP Spot Runner Fleet Reconciler & KV Quota Conservation.
//!
//! Subsystems:
//! 1. Multi-tick state machine (`creating` -> `booting` -> `done`).
//! 2. Floor target keeper (`controlled_targets`: maintains >= 1 managed host per target,
//!    >= 16 vCPU / 32 GiB RAM, 2 runners @ 7 vCPU / 14 GiB RAM, daily cap <= $1.50/day).
//! 3. Scale-up policy: scale up additional Spot hosts ONLY when `queued_jobs >= 20`.
//! 4. Preempted VM (`TERMINATED` GCE instances) deletion with `deleteDisk=ALL`.
//! 5. Stale runner registration cleanup (`offline` and `!busy` runners without an active VM).
//! 6. 240s concurrency lease.
//! 7. Strict Diff Gating & KV Quota Conservation:
//!    - Canonical `fleet_fingerprint` hashing.
//!    - **Skip `SPOT_KV.put` entirely on unchanged ticks** (0 writes on unchanged ticks).
//!    - Coarse heartbeat (>= 30-60 min) periodic update.
//!    - Steady-state budget < 50 writes/day.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::gcp::{GceAttachedDisk, GceInsertInstanceRequest, GceMetadata, GceOperation};
use crate::github::RunnerBootstrapConfig;
use crate::patch::controlled_targets;
use crate::state::{load_state, save_state, InstanceRecord, KvStoreBackend, StateError};

pub const DEFAULT_MACHINE_TYPE: &str = "c4d-highcpu-16";
pub const DEFAULT_ZONE: &str = "us-central1-a";
pub const MIN_HOST_VCPU: u32 = 16;
pub const MIN_HOST_RAM_GIB: u32 = 32;
pub const RUNNERS_PER_HOST: u32 = 2;
pub const RUNNER_VCPU: u32 = 7;
pub const RUNNER_RAM_GIB: u32 = 14;
pub const MIN_QUEUED_JOBS_THRESHOLD: u32 = 20;
pub const MAX_DAILY_USD_CAP: f64 = 1.50;

/// ISA features a `DEFAULT_MACHINE_TYPE` host (AMD EPYC Zen 5) has. Compared with
/// `normalize_isa_name`, so `avx512-vbmi2`, `avx512_vbmi2` and `AVX512VBMI2` all match.
const FLOOR_HOST_ISA: &[&str] = &[
    "sse4.2",
    "popcnt",
    "avx",
    "avx2",
    "fma",
    "f16c",
    "bmi1",
    "bmi2",
    "aes",
    "pclmulqdq",
    "sha",
    "vaes",
    "vpclmulqdq",
    "gfni",
    "avx-vnni",
    "avx512",
    "avx512f",
    "avx512cd",
    "avx512bw",
    "avx512dq",
    "avx512vl",
    "avx512-ifma",
    "avx512-vbmi",
    "avx512-vbmi2",
    "avx512-vnni",
    "avx512-bitalg",
    "avx512-vpopcntdq",
    "avx512-bf16",
    "avx512-vp2intersect",
    "x86-64-v2",
    "x86-64-v3",
    "x86-64-v4",
];

/// Prefixes that mark an extra label as naming an ISA feature, so it gets the same check.
const ISA_LABEL_PREFIXES: &[&str] = &["amx", "avx", "apx", "sse", "sve", "sme", "neon", "x8664v"];

fn normalize_isa_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn floor_host_has_isa(name: &str) -> bool {
    let wanted = normalize_isa_name(name);
    FLOOR_HOST_ISA
        .iter()
        .any(|have| normalize_isa_name(have) == wanted)
}

/// The first ISA the patch asks for that a floor host lacks: any `isa` entry, or an extra
/// label that names an ISA feature. A host registered with that label would take jobs it
/// can't run.
fn missing_floor_host_isa(patch: &crate::patch::RunnerPatch) -> Option<&str> {
    let named_isa = patch.hardware.extra_labels.iter().filter(|l| {
        let n = normalize_isa_name(l);
        ISA_LABEL_PREFIXES.iter().any(|p| n.starts_with(p))
    });
    patch
        .hardware
        .isa
        .iter()
        .chain(named_isa)
        .map(|l| l.as_str())
        .find(|l| !floor_host_has_isa(l))
}
pub const RECONCILER_LEASE_TTL_SECS: u64 = 240;
pub const HEARTBEAT_INTERVAL_SECS: u64 = 1800; // 30 minutes
pub const LAUNCH_TIMEOUT_SECS: u64 = 900; // 15 minutes

/// Generate a unique 8-character hex entropy suffix for instance names.
/// Uses getrandom (supported in Wasm via js and native targets).
fn generate_unique_suffix(now: u64) -> String {
    let mut bytes = [0u8; 4];
    if getrandom::getrandom(&mut bytes).is_ok() {
        hex::encode(bytes)
    } else {
        let tick = TICK_COUNTER.load(Ordering::Relaxed);
        format!("{:08x}", (now ^ (tick as u64)) as u32)
    }
}

// ============================================================================
// Data Types & State Machine Models
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LaunchPhase {
    Creating,
    Booting,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaunchOperation {
    pub target: String,
    pub host_name: String,
    pub zone: String,
    pub machine_type: String,
    pub phase: LaunchPhase,
    pub deployment_id: String,
    pub started_at: u64,
    #[serde(default)]
    pub instance_id: Option<String>,
    #[serde(default)]
    pub expected_runners: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReconciliationReport {
    pub tick: u64,
    pub status: String,
    pub launched_hosts: Vec<String>,
    pub cleaned_vms: Vec<String>,
    pub cleaned_runners: Vec<String>,
    pub snapshot_written: bool,
    pub kv_puts: usize,
    /// Floor targets that launched nothing this tick, each as `<target>: <reason>`.
    #[serde(default)]
    pub held_floor_targets: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReconcilerError {
    #[error("State error: {0}")]
    State(#[from] StateError),
    #[error("GCP error: {0}")]
    Gcp(String),
    #[error("GitHub error: {0}")]
    Github(String),
    #[error("Validation error: {0}")]
    Validation(String),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

// ============================================================================
// Provider Traits for Offline Unit Testing and Production Execution
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimpleGceInstance {
    pub id: Option<String>,
    pub name: String,
    pub zone: String,
    pub machine_type: String,
    pub status: String,
    pub metadata: GceMetadata,
    pub disks: Vec<GceAttachedDisk>,
}

impl SimpleGceInstance {
    pub fn zone_short(&self) -> &str {
        self.zone.rsplit('/').next().unwrap_or(&self.zone)
    }

    pub fn machine_type_short(&self) -> &str {
        self.machine_type
            .rsplit('/')
            .next()
            .unwrap_or(&self.machine_type)
    }

    pub fn started_epoch(&self) -> Option<u64> {
        if let Ok(guard) = GCE_INSTANCE_TIMESTAMPS.lock() {
            if let Some(ref map) = *guard {
                if let Some((Some(start_ep), _)) = map.get(&self.name) {
                    return Some(*start_ep);
                }
            }
        }
        crate::state::parse_launch_epoch_from_name(&self.name)
    }

    pub fn stopped_epoch(&self) -> Option<u64> {
        if let Ok(guard) = GCE_INSTANCE_TIMESTAMPS.lock() {
            if let Some(ref map) = *guard {
                if let Some((_, Some(stop_ep))) = map.get(&self.name) {
                    return Some(*stop_ep);
                }
            }
        }
        None
    }
}

fn parse_rfc3339_epoch(ts: Option<&str>) -> Option<u64> {
    let raw = ts?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .and_then(|dt| u64::try_from(dt.timestamp()).ok())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimpleGitHubRunner {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub busy: bool,
}

#[async_trait::async_trait(?Send)]
pub trait GcpReconcilerClient {
    async fn list_instances(
        &self,
        project: &str,
        now: u64,
    ) -> Result<Vec<SimpleGceInstance>, ReconcilerError>;
    async fn insert_instance(
        &self,
        project: &str,
        zone: &str,
        req: &GceInsertInstanceRequest,
        source_instance_template: Option<&str>,
        now: u64,
    ) -> Result<GceOperation, ReconcilerError>;
    async fn delete_instance(
        &self,
        project: &str,
        zone: &str,
        instance: &str,
        now: u64,
    ) -> Result<GceOperation, ReconcilerError>;
    async fn scrub_startup_script(
        &self,
        project: &str,
        zone: &str,
        instance: &str,
        current_metadata: &GceMetadata,
        now: u64,
    ) -> Result<GceOperation, ReconcilerError>;
    /// Reads a zone operation. `Ok(None)` means the client can't look operations up.
    async fn get_zone_operation(
        &self,
        _project: &str,
        _zone: &str,
        _operation: &str,
        _now: u64,
    ) -> Result<Option<GceOperation>, ReconcilerError> {
        Ok(None)
    }
}

#[async_trait::async_trait(?Send)]
pub trait GitHubReconcilerClient {
    async fn list_runners(
        &self,
        target_api_path: &str,
    ) -> Result<Vec<SimpleGitHubRunner>, ReconcilerError>;
    async fn delete_runner(
        &self,
        target_api_path: &str,
        runner_id: u64,
    ) -> Result<(), ReconcilerError>;
    async fn mint_2slot_runner_configs(
        &self,
        target_api_path: &str,
        vm_name: &str,
        runner_prefix: &str,
        runner_group_id: u32,
        labels: &[String],
    ) -> Result<RunnerBootstrapConfig, ReconcilerError>;
    async fn count_queued_jobs(&self, owner: &str, repo: &str) -> Result<u32, ReconcilerError>;
    /// The `runs-on` labels of jobs waiting in GitHub's queue for `target` (`org` or
    /// `owner/repo`). Autoscaling runner pools start hosts for the ones their runners can take.
    async fn queued_job_labels(
        &self,
        _target: &str,
        _now: u64,
    ) -> Result<Vec<Vec<String>>, ReconcilerError> {
        Ok(Vec::new())
    }
    /// The target's effective runner patch from the config repo. `Ok(None)` means this client
    /// has no config repo to read (simulation and test doubles), and the floor keeper falls back
    /// to its built-in template manifest.
    async fn fetch_target_patch(
        &self,
        _target: &str,
    ) -> Result<Option<crate::patch::RunnerPatch>, ReconcilerError> {
        Ok(None)
    }
}

// ============================================================================
// Production Adapter Implementations
// ============================================================================

#[async_trait::async_trait(?Send)]
impl<T: crate::gcp::GcpHttpTransport> GcpReconcilerClient for crate::gcp::GceComputeClient<T> {
    async fn list_instances(
        &self,
        _project: &str,
        now: u64,
    ) -> Result<Vec<SimpleGceInstance>, ReconcilerError> {
        let list = self
            .list_instances(now)
            .await
            .map_err(|e| ReconcilerError::Gcp(e.to_string()))?;
        let mut ts_map = std::collections::HashMap::new();
        let out = list
            .into_iter()
            .map(|i| {
                let start_ep = parse_rfc3339_epoch(i.last_start_timestamp.as_deref())
                    .or_else(|| parse_rfc3339_epoch(i.creation_timestamp.as_deref()));
                let stop_ep = parse_rfc3339_epoch(i.last_stop_timestamp.as_deref());
                if start_ep.is_some() || stop_ep.is_some() {
                    ts_map.insert(i.name.clone(), (start_ep, stop_ep));
                }
                SimpleGceInstance {
                    id: i.id,
                    name: i.name,
                    zone: i.zone,
                    machine_type: i.machine_type,
                    status: i.status,
                    metadata: i.metadata,
                    disks: i.disks,
                }
            })
            .collect();
        if let Ok(mut guard) = GCE_INSTANCE_TIMESTAMPS.lock() {
            *guard = Some(ts_map);
        }
        Ok(out)
    }

    async fn insert_instance(
        &self,
        _project: &str,
        zone: &str,
        req: &GceInsertInstanceRequest,
        source_instance_template: Option<&str>,
        now: u64,
    ) -> Result<GceOperation, ReconcilerError> {
        self.insert_instance(zone, req, source_instance_template, now)
            .await
            .map_err(|e| ReconcilerError::Gcp(e.to_string()))
    }

    async fn delete_instance(
        &self,
        _project: &str,
        zone: &str,
        instance: &str,
        now: u64,
    ) -> Result<GceOperation, ReconcilerError> {
        self.delete_instance(zone, instance, now)
            .await
            .map_err(|e| ReconcilerError::Gcp(e.to_string()))
    }

    async fn get_zone_operation(
        &self,
        _project: &str,
        zone: &str,
        operation: &str,
        now: u64,
    ) -> Result<Option<GceOperation>, ReconcilerError> {
        self.get_zone_operation(zone, operation, now)
            .await
            .map(Some)
            .map_err(|e| ReconcilerError::Gcp(e.to_string()))
    }

    async fn scrub_startup_script(
        &self,
        _project: &str,
        zone: &str,
        instance: &str,
        current_metadata: &GceMetadata,
        now: u64,
    ) -> Result<GceOperation, ReconcilerError> {
        self.scrub_startup_script(zone, instance, current_metadata, now)
            .await
            .map_err(|e| ReconcilerError::Gcp(e.to_string()))
    }
}

#[async_trait::async_trait(?Send)]
impl GitHubReconcilerClient for crate::github::GitHubActionsClient {
    async fn list_runners(
        &self,
        target_api_path: &str,
    ) -> Result<Vec<SimpleGitHubRunner>, ReconcilerError> {
        let list = self
            .list_runners(target_api_path)
            .await
            .map_err(|e| ReconcilerError::Github(e.to_string()))?;
        Ok(list
            .into_iter()
            .map(|r| SimpleGitHubRunner {
                id: r.id,
                name: r.name,
                status: r.status,
                busy: r.busy,
            })
            .collect())
    }

    async fn delete_runner(
        &self,
        target_api_path: &str,
        runner_id: u64,
    ) -> Result<(), ReconcilerError> {
        self.delete_runner(target_api_path, runner_id)
            .await
            .map_err(|e| ReconcilerError::Github(e.to_string()))
    }

    async fn mint_2slot_runner_configs(
        &self,
        target_api_path: &str,
        vm_name: &str,
        runner_prefix: &str,
        runner_group_id: u32,
        labels: &[String],
    ) -> Result<RunnerBootstrapConfig, ReconcilerError> {
        // The startup script registers persistent runners with `config.sh --token` and keeps them on the
        // data disk; it has no use for just-in-time configs, which would leave it without a token. The runner
        // names, group and labels go to `config.sh` through the script.
        let _ = (vm_name, runner_prefix, runner_group_id, labels);
        self.mint_registration_token(target_api_path)
            .await
            .map(|token| RunnerBootstrapConfig::RegistrationToken { token })
            .map_err(|e| ReconcilerError::Github(e.to_string()))
    }

    async fn count_queued_jobs(&self, owner: &str, repo: &str) -> Result<u32, ReconcilerError> {
        self.count_queued_jobs_for_repo(owner, repo)
            .await
            .map_err(|e| ReconcilerError::Github(e.to_string()))
    }

    async fn queued_job_labels(
        &self,
        target: &str,
        now: u64,
    ) -> Result<Vec<Vec<String>>, ReconcilerError> {
        crate::github::GitHubActionsClient::queued_job_labels(self, target, now)
            .await
            .map_err(|e| ReconcilerError::Github(e.to_string()))
    }

    async fn fetch_target_patch(
        &self,
        target: &str,
    ) -> Result<Option<crate::patch::RunnerPatch>, ReconcilerError> {
        crate::github::GitHubActionsClient::fetch_target_patch(self, target)
            .await
            .map(Some)
            .map_err(|e| ReconcilerError::Github(e.to_string()))
    }
}

// ============================================================================
// Global State & Simulation / Telemetry Tracking
// ============================================================================

static TICK_COUNTER: AtomicU64 = AtomicU64::new(0);
static RECONCILER_LEASE: Mutex<Option<u64>> = Mutex::new(None);
static LAST_FLEET_FINGERPRINT: Mutex<Option<String>> = Mutex::new(None);
static ACTIVE_LAUNCHES: Mutex<Vec<LaunchOperation>> = Mutex::new(Vec::new());
static GCE_INSTANCE_TIMESTAMPS: Mutex<
    Option<std::collections::HashMap<String, (Option<u64>, Option<u64>)>>,
> = Mutex::new(None);

// Test injection stores for E2E and unit test harnesses
static INJECTED_TERMINATED_VMS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static INJECTED_STALE_RUNNERS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static TOTAL_KV_PUTS: AtomicUsize = AtomicUsize::new(0);
static TOTAL_KV_GETS: AtomicUsize = AtomicUsize::new(0);
static ISOLATE_CACHE_HITS: AtomicUsize = AtomicUsize::new(0);

// Simulated provider state for local/simulation test environments
static SIMULATED_INSTANCES: Mutex<Vec<SimpleGceInstance>> = Mutex::new(Vec::new());
static SIMULATED_RUNNERS: Mutex<Vec<SimpleGitHubRunner>> = Mutex::new(Vec::new());
static RECONCILER_SESSION_SECRET: Mutex<Option<String>> = Mutex::new(None);

pub fn set_reconciler_session_secret(secret: Option<String>) {
    *RECONCILER_SESSION_SECRET.lock().unwrap() = secret.filter(|s| !s.trim().is_empty());
}

fn current_reconciler_session_secret() -> String {
    RECONCILER_SESSION_SECRET
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| "default-reconciler-builder-queue-secret".to_string())
}

pub fn get_reconciler_ticks() -> u64 {
    TICK_COUNTER.load(Ordering::SeqCst)
}

pub fn increment_kv_gets() {
    TOTAL_KV_GETS.fetch_add(1, Ordering::SeqCst);
}

pub fn increment_cache_hits() {
    ISOLATE_CACHE_HITS.fetch_add(1, Ordering::SeqCst);
}

pub fn get_kv_stats() -> (usize, usize, usize) {
    (
        TOTAL_KV_PUTS.load(Ordering::SeqCst),
        TOTAL_KV_GETS.load(Ordering::SeqCst),
        ISOLATE_CACHE_HITS.load(Ordering::SeqCst),
    )
}

pub fn inject_terminated_vm(name: String) {
    INJECTED_TERMINATED_VMS.lock().unwrap().push(name);
}

pub fn inject_stale_runner(runner_id: String) {
    INJECTED_STALE_RUNNERS.lock().unwrap().push(runner_id);
}

pub fn reset_reconciler_state() {
    TICK_COUNTER.store(0, Ordering::SeqCst);
    *RECONCILER_LEASE.lock().unwrap() = None;
    *LAST_FLEET_FINGERPRINT.lock().unwrap() = None;
    ACTIVE_LAUNCHES.lock().unwrap().clear();
    INJECTED_TERMINATED_VMS.lock().unwrap().clear();
    INJECTED_STALE_RUNNERS.lock().unwrap().clear();
    SIMULATED_INSTANCES.lock().unwrap().clear();
    SIMULATED_RUNNERS.lock().unwrap().clear();
    *GCE_INSTANCE_TIMESTAMPS.lock().unwrap() = None;
    TOTAL_KV_PUTS.store(0, Ordering::SeqCst);
    TOTAL_KV_GETS.store(0, Ordering::SeqCst);
    ISOLATE_CACHE_HITS.store(0, Ordering::SeqCst);
}

pub fn set_reconciler_lease(expires_at: Option<u64>) {
    *RECONCILER_LEASE.lock().unwrap() = expires_at;
}

pub fn inject_active_launch(op: LaunchOperation) {
    ACTIVE_LAUNCHES.lock().unwrap().push(op);
}

pub fn get_active_launches() -> Vec<LaunchOperation> {
    ACTIVE_LAUNCHES.lock().unwrap().clone()
}

#[derive(Debug, Default, Clone)]
pub struct SimulatedFleetProvider;

#[async_trait::async_trait(?Send)]
impl GcpReconcilerClient for SimulatedFleetProvider {
    async fn list_instances(
        &self,
        _project: &str,
        _now: u64,
    ) -> Result<Vec<SimpleGceInstance>, ReconcilerError> {
        Ok(SIMULATED_INSTANCES.lock().unwrap().clone())
    }

    async fn insert_instance(
        &self,
        _project: &str,
        zone: &str,
        req: &GceInsertInstanceRequest,
        _source_instance_template: Option<&str>,
        _now: u64,
    ) -> Result<GceOperation, ReconcilerError> {
        let inst = SimpleGceInstance {
            id: Some(format!("sim-{}", req.name)),
            name: req.name.clone(),
            zone: zone.to_string(),
            machine_type: req.machine_type.clone(),
            status: "RUNNING".to_string(),
            metadata: req.metadata.clone(),
            disks: req.disks.clone(),
        };
        SIMULATED_INSTANCES.lock().unwrap().push(inst);
        Ok(GceOperation {
            id: Some(format!("op-{}", req.name)),
            name: Some(format!("op-{}", req.name)),
            status: "DONE".to_string(),
            target_link: None,
            error: None,
        })
    }

    async fn delete_instance(
        &self,
        _project: &str,
        _zone: &str,
        instance: &str,
        _now: u64,
    ) -> Result<GceOperation, ReconcilerError> {
        let mut list = SIMULATED_INSTANCES.lock().unwrap();
        list.retain(|i| i.name != instance);
        Ok(GceOperation {
            id: Some(format!("op-del-{}", instance)),
            name: Some(format!("op-del-{}", instance)),
            status: "DONE".to_string(),
            target_link: None,
            error: None,
        })
    }

    async fn scrub_startup_script(
        &self,
        _project: &str,
        _zone: &str,
        instance: &str,
        current_metadata: &GceMetadata,
        _now: u64,
    ) -> Result<GceOperation, ReconcilerError> {
        let mut list = SIMULATED_INSTANCES.lock().unwrap();
        if let Some(inst) = list.iter_mut().find(|i| i.name == instance) {
            let mut new_meta = current_metadata.clone();
            new_meta.items.retain(|item| {
                !crate::gcp::SCRUBBED_BOOTSTRAP_METADATA_KEYS.contains(&item.key.as_str())
            });
            inst.metadata = new_meta;
        }
        Ok(GceOperation {
            id: Some(format!("op-scrub-{}", instance)),
            name: Some(format!("op-scrub-{}", instance)),
            status: "DONE".to_string(),
            target_link: None,
            error: None,
        })
    }
}

#[async_trait::async_trait(?Send)]
impl GitHubReconcilerClient for SimulatedFleetProvider {
    async fn list_runners(
        &self,
        _target_api_path: &str,
    ) -> Result<Vec<SimpleGitHubRunner>, ReconcilerError> {
        Ok(SIMULATED_RUNNERS.lock().unwrap().clone())
    }

    async fn delete_runner(
        &self,
        _target_api_path: &str,
        runner_id: u64,
    ) -> Result<(), ReconcilerError> {
        let mut list = SIMULATED_RUNNERS.lock().unwrap();
        list.retain(|r| r.id != runner_id);
        Ok(())
    }

    async fn mint_2slot_runner_configs(
        &self,
        _target_api_path: &str,
        _vm_name: &str,
        _runner_prefix: &str,
        _runner_group_id: u32,
        _labels: &[String],
    ) -> Result<RunnerBootstrapConfig, ReconcilerError> {
        Ok(RunnerBootstrapConfig::JitConfig {
            runner_1_jitconfig: "simulated-jit-1".to_string(),
            runner_2_jitconfig: "simulated-jit-2".to_string(),
        })
    }

    async fn count_queued_jobs(&self, _owner: &str, _repo: &str) -> Result<u32, ReconcilerError> {
        Ok(0)
    }
}

pub async fn reconcile_worker_fleet<K: KvStoreBackend>(
    kv: &K,
    env_gcp_sa_key: Option<&str>,
    env_gh_token: Option<&str>,
    now: u64,
) -> Result<ReconciliationReport, ReconcilerError> {
    if let (Some(sa_key), Some(gh_tok)) = (env_gcp_sa_key, env_gh_token) {
        if !sa_key.trim().is_empty() && !gh_tok.trim().is_empty() {
            if let Ok(creds) = serde_json::from_str::<crate::gcp::GcpCredentials>(sa_key) {
                // The project always comes from the service account key; no project ID is compiled in.
                let project = match creds.project_id.clone().filter(|p| !p.trim().is_empty()) {
                    Some(p) => p,
                    None => {
                        return Err(ReconcilerError::Gcp(
                            "GCP service account key has no project_id".to_string(),
                        ));
                    }
                };
                let gcp_client = crate::gcp::GceComputeClient::new(
                    creds,
                    project,
                    crate::gcp::WorkerGcpTransport,
                );
                let gh_client = crate::github::GitHubActionsClient::new(
                    gh_tok.to_string(),
                    std::sync::Arc::new(crate::patch_console::WorkerGitHubTransport),
                );
                return run_reconciliation(kv, &gcp_client, &gh_client, now).await;
            }
        }
    }

    let sim = SimulatedFleetProvider;
    run_reconciliation(kv, &sim, &sim, now).await
}

fn apply_gce_instance_targets_to_overview(
    ov: &mut serde_json::Value,
    instances: &[SimpleGceInstance],
) -> bool {
    let mut gce_targets: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    let mut gce_runner_counts: std::collections::HashMap<&str, u32> =
        std::collections::HashMap::new();
    for inst in instances {
        let target_opt = inst
            .metadata
            .get("spot-runner-registration-target")
            .or_else(|| inst.metadata.get("spot-runner-patch-target"))
            .or_else(|| inst.metadata.get("spot-target"))
            .or_else(|| inst.metadata.get("spot-runner-target"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(t) = target_opt {
            gce_targets.insert(inst.name.as_str(), t.to_string());
        }
        if let Some(rc) = inst
            .metadata
            .get("spot-runner-count")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|&c| c > 0)
        {
            gce_runner_counts.insert(inst.name.as_str(), rc);
        }
    }
    if gce_targets.is_empty() && gce_runner_counts.is_empty() {
        return false;
    }
    let mut changed = false;
    if let Some(arr) = ov
        .get_mut("instances_view")
        .and_then(|iv| iv.get_mut("instances"))
        .and_then(|v| v.as_array_mut())
    {
        for item in arr.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                if let Some(name) = obj
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                {
                    if let Some(target) = gce_targets.get(name.as_str()) {
                        let existing = obj
                            .get("registration_target")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if existing != target {
                            obj.insert(
                                "registration_target".to_string(),
                                serde_json::json!(target),
                            );
                            obj.insert("target".to_string(), serde_json::json!(target));
                            changed = true;
                        }
                    }
                    if let Some(&rc) = gce_runner_counts.get(name.as_str()) {
                        let existing_rc = obj
                            .get("runners_count")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u32;
                        if existing_rc != rc {
                            obj.insert("runners_count".to_string(), serde_json::json!(rc));
                            obj.insert("runners_count_known".to_string(), serde_json::json!(true));
                            obj.insert("runner_limits_known".to_string(), serde_json::json!(true));
                            let vcpu =
                                obj.get("vcpu").and_then(|v| v.as_u64()).unwrap_or(16) as u32;
                            let per_vcpu = (vcpu / rc.max(1)).max(1);
                            obj.insert("runner_vcpu".to_string(), serde_json::json!(per_vcpu));
                            obj.insert("runner_ram_gib".to_string(), serde_json::json!(14));
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    changed
}

pub async fn run_inventory_refresh<K, G>(
    kv: &K,
    gcp: &G,
    now: u64,
) -> Result<ReconciliationReport, ReconcilerError>
where
    K: KvStoreBackend,
    G: GcpReconcilerClient,
{
    let tick = TICK_COUNTER.fetch_add(1, Ordering::SeqCst) + 1;

    // Check writer serialization lease: if reconciler is currently running, skip
    {
        let lease_guard = RECONCILER_LEASE.lock().unwrap();
        if let Some(expires_at) = *lease_guard {
            if now < expires_at {
                return Ok(ReconciliationReport {
                    tick,
                    status: "skipped_lease_active".to_string(),
                    launched_hosts: vec![],
                    cleaned_vms: vec![],
                    cleaned_runners: vec![],
                    snapshot_written: false,
                    kv_puts: TOTAL_KV_PUTS.load(Ordering::SeqCst),
                    held_floor_targets: vec![],
                });
            }
        }
    }

    let (initial_bundle, _) = load_state(kv, now).await?;
    let project = initial_bundle.state.project.clone();

    let instances = gcp
        .list_instances(&project, now)
        .await
        .map_err(|e| ReconcilerError::Gcp(e.to_string()))?;

    // Reload freshest state from KV right before merge and save to prevent clobbering concurrent state changes
    let (mut fresh_bundle, _) = load_state(kv, now).await?;

    let fi = serde_json::json!({
        "source": "gce",
        "last_success_at": crate::state::chrono_iso(now),
        "last_success_epoch": now,
        "stale": false,
        "stale_reason": serde_json::Value::Null,
        "last_error": serde_json::Value::Null
    });
    let initial_refresh = fresh_bundle.state.fleet_inventory.is_null();
    fresh_bundle.state.fleet_inventory = fi.clone();
    if let Some(ref mut ov) = fresh_bundle.state.overview {
        if let Some(obj) = ov.as_object_mut() {
            obj.insert("fleet_inventory".to_string(), fi.clone());
            if let Some(iv) = obj
                .get_mut("instances_view")
                .and_then(|v| v.as_object_mut())
            {
                iv.insert("fleet_inventory".to_string(), fi);
            }
        }
    }

    let existing_by_name: std::collections::HashMap<String, InstanceRecord> = fresh_bundle
        .state
        .instances
        .iter()
        .map(|inst| (inst.name.clone(), inst.clone()))
        .collect();

    let gce_stop_epochs: std::collections::HashMap<String, u64> = instances
        .iter()
        .filter_map(|i| i.stopped_epoch().map(|ep| (i.name.clone(), ep)))
        .collect();

    let new_instances_view: Vec<InstanceRecord> = instances
        .iter()
        .filter(|i| {
            let is_runner = i.name.starts_with("oxidex-runners-");
            let is_builder = i.name.starts_with("builder-");
            (is_runner || is_builder) && !i.status.eq_ignore_ascii_case("TERMINATED")
        })
        .map(|i| {
            let is_builder = i.name.starts_with("builder-");
            let norm_zone = i.zone_short().to_string();
            let norm_region = norm_zone.split('-').take(2).collect::<Vec<_>>().join("-");
            let norm_machine_type = i.machine_type_short().to_string();
            let gce_id = i.id.clone().unwrap_or_else(|| i.name.clone());
            let meta_runner_count = i
                .metadata
                .get("spot-runner-count")
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|&c| c > 0);
            let (inferred_vcpu, inferred_ram_gib) =
                crate::state::infer_machine_type_vcpu_ram(&norm_machine_type, is_builder);

            if let Some(existing) = existing_by_name.get(&i.name) {
                // If GCE ID changed, a new VM was created under the same name: reset identity and start timestamps
                let id_changed =
                    !existing.id.is_empty() && !gce_id.is_empty() && existing.id != gce_id;
                if !id_changed {
                    let mut rec = existing.clone();
                    rec.status = i.status.clone();
                    rec.zone = norm_zone.clone();
                    rec.region = norm_region.clone();
                    rec.machine_type = norm_machine_type.clone();
                    if rec.created_epoch.is_none() {
                        if let Some(ep) = i.started_epoch() {
                            rec.created_epoch = Some(ep);
                            rec.created_at = Some(crate::state::chrono_iso(ep));
                        }
                    }
                    if is_builder {
                        rec.role = "rust_builder".to_string();
                        rec.vcpu = 16;
                        rec.ram_gib = 32;
                        rec.runners_count = 0;
                        rec.runners_count_known = true;
                        rec.runner_limits_known = true;
                    } else if let Some(rc) = meta_runner_count {
                        rec.vcpu = inferred_vcpu;
                        rec.ram_gib = inferred_ram_gib;
                        rec.runners_count = rc;
                        rec.runners_count_known = true;
                        rec.runner_limits_known = true;
                    }
                    return rec;
                }
            }
            let launch_epoch = i.started_epoch();
            let created_at = launch_epoch.map(crate::state::chrono_iso);
            InstanceRecord {
                id: gce_id,
                name: i.name.clone(),
                zone: norm_zone,
                region: norm_region,
                machine_type: norm_machine_type,
                status: i.status.clone(),
                role: if is_builder {
                    "rust_builder".to_string()
                } else {
                    "cicd_runner".to_string()
                },
                vcpu: inferred_vcpu,
                ram_gib: inferred_ram_gib,
                runners_count: if is_builder {
                    0
                } else {
                    meta_runner_count.unwrap_or(0)
                },
                runners_count_known: is_builder || meta_runner_count.is_some(),
                runner_limits_known: is_builder || meta_runner_count.is_some(),
                created_at,
                created_epoch: launch_epoch,
            }
        })
        .collect();

    let overview_changed = if let Some(ref mut ov) = fresh_bundle.state.overview {
        let ledger_changed = crate::state::reconcile_overview_instances_ledger(
            ov,
            &fresh_bundle.state.instances,
            &new_instances_view,
            &gce_stop_epochs,
            true,
            now,
        );
        let targets_changed = apply_gce_instance_targets_to_overview(ov, &instances);
        ledger_changed || targets_changed
    } else {
        false
    };

    let instances_changed = fresh_bundle.state.instances_view != new_instances_view;
    let snapshot_written = if instances_changed || overview_changed || initial_refresh {
        fresh_bundle.state.instances_view = new_instances_view.clone();
        fresh_bundle.state.instances = new_instances_view;
        fresh_bundle.state.updated_at = now;
        save_state(kv, &mut fresh_bundle, now).await?;
        TOTAL_KV_PUTS.fetch_add(1, Ordering::SeqCst);
        true
    } else {
        false
    };

    Ok(ReconciliationReport {
        tick,
        status: "inventory_refresh_success".to_string(),
        launched_hosts: vec![],
        cleaned_vms: vec![],
        cleaned_runners: vec![],
        snapshot_written,
        kv_puts: TOTAL_KV_PUTS.load(Ordering::SeqCst),
        held_floor_targets: vec![],
    })
}

pub async fn refresh_fleet_inventory<K: KvStoreBackend>(
    kv: &K,
    env_gcp_sa_key: Option<&str>,
    now: u64,
) -> Result<ReconciliationReport, ReconcilerError> {
    if let Some(sa_key) = env_gcp_sa_key {
        if !sa_key.trim().is_empty() {
            match serde_json::from_str::<crate::gcp::GcpCredentials>(sa_key) {
                Ok(creds) => {
                    // The project always comes from the service account key; no project ID is compiled in.
                    let project = match creds.project_id.clone().filter(|p| !p.trim().is_empty()) {
                        Some(p) => p,
                        None => {
                            return Err(ReconcilerError::Gcp(
                                "GCP service account key has no project_id".to_string(),
                            ));
                        }
                    };
                    let gcp_client = crate::gcp::GceComputeClient::new(
                        creds,
                        project,
                        crate::gcp::WorkerGcpTransport,
                    );
                    return run_inventory_refresh(kv, &gcp_client, now).await;
                }
                Err(e) => {
                    return Err(ReconcilerError::Gcp(format!(
                        "Malformed GCP credentials: {e}"
                    )));
                }
            }
        }
    }

    Err(ReconcilerError::Gcp(
        "GCP service account key is missing or empty; cannot refresh live inventory without credentials".to_string(),
    ))
}

// ============================================================================
// Canonical Fleet Fingerprinting
// ============================================================================

pub fn compute_fleet_fingerprint(
    instances: &[SimpleGceInstance],
    runners: &[SimpleGitHubRunner],
    queued_jobs: u32,
    launches: &[LaunchOperation],
) -> String {
    let mut hasher = Sha256::new();

    // 1. Instances sorted by (name, zone, status, machine_type)
    let mut inst_summary: Vec<_> = instances
        .iter()
        .map(|i| (&i.name, &i.zone, &i.status, &i.machine_type))
        .collect();
    inst_summary.sort();
    for (n, z, s, m) in inst_summary {
        hasher.update(n.as_bytes());
        hasher.update(b":");
        hasher.update(z.as_bytes());
        hasher.update(b":");
        hasher.update(s.as_bytes());
        hasher.update(b":");
        hasher.update(m.as_bytes());
        hasher.update(b";");
    }

    // 2. Runners sorted by ID
    let mut runner_summary: Vec<_> = runners
        .iter()
        .map(|r| (r.id, &r.name, &r.status, r.busy))
        .collect();
    runner_summary.sort_by_key(|(id, ..)| *id);
    for (id, n, s, b) in runner_summary {
        hasher.update(id.to_string().as_bytes());
        hasher.update(b":");
        hasher.update(n.as_bytes());
        hasher.update(b":");
        hasher.update(s.as_bytes());
        hasher.update(if b { b":busy;" } else { b":idle;" });
    }

    // 3. Queued jobs count
    hasher.update(queued_jobs.to_string().as_bytes());
    hasher.update(b";");

    // 4. In-flight launches sorted by host_name
    let mut launch_summary: Vec<_> = launches
        .iter()
        .map(|l| (&l.host_name, format!("{:?}", l.phase)))
        .collect();
    launch_summary.sort();
    for (h, p) in launch_summary {
        hasher.update(h.as_bytes());
        hasher.update(b":");
        hasher.update(p.as_bytes());
        hasher.update(b";");
    }

    hex::encode(hasher.finalize())
}

// ============================================================================
// Runner Pool Host Launch
// ============================================================================

/// Launches one host for a runner pool and returns its name and the GCE insert operation's name,
/// or why it couldn't.
async fn launch_pool_host<G, H>(
    gcp: &G,
    gh: &H,
    project: &str,
    pool: &crate::runner_pools::RunnerPool,
    now: u64,
) -> Result<(String, Option<String>), String>
where
    G: GcpReconcilerClient,
    H: GitHubReconcilerClient,
{
    use crate::runner_pools as rp;

    let host_name = rp::pool_host_name(&pool.id, now, &generate_unique_suffix(now));
    let labels = rp::pool_labels(pool);
    let gh_target = rp::target_api_path(&pool.target);
    let (runner_group, runner_group_id) = rp::runner_group_for(&pool.target);

    let token = match gh
        .mint_2slot_runner_configs(
            &gh_target,
            &host_name,
            rp::POOL_RUNNER_PREFIX,
            runner_group_id,
            &labels,
        )
        .await
    {
        Ok(RunnerBootstrapConfig::RegistrationToken { token }) if !token.is_empty() => token,
        Ok(RunnerBootstrapConfig::RegistrationToken { .. }) => {
            return Err("GitHub returned an empty runner registration token".to_string())
        }
        Ok(RunnerBootstrapConfig::JitConfig { .. }) => {
            return Err(
                "pool hosts need a registration token, not just-in-time configs".to_string(),
            )
        }
        Err(e) => return Err(format!("runner registration token unavailable: {}", e)),
    };

    let patch = rp::pool_runner_patch(pool);
    let manifest_val = match &patch {
        Some(p) => serde_json::to_value(p).unwrap_or(serde_json::Value::Null),
        None => serde_json::json!({}),
    };
    let patch_sha = patch
        .as_ref()
        .map(|p| p.patch_sha256())
        .unwrap_or_else(|| "0".repeat(64));
    let patch_json = serde_json::to_string(&manifest_val).unwrap_or_else(|_| "{}".to_string());

    let data_disk_device = crate::gcp::runner_data_disk_device_name(&host_name);
    let deployment_id = format!("dep-pool-{}-{}", pool.id, now);
    let runner_cpu_limit = pool.runner_vcpu.to_string();
    let labels_csv = labels.join(",");
    let startup_params = crate::github::StartupParams {
        disk_device_name: &data_disk_device,
        instance_name: &host_name,
        deployment_id: &deployment_id,
        org: &pool.target,
        runner_prefix: rp::POOL_RUNNER_PREFIX,
        runner_group,
        runner_labels: &labels_csv,
        registration_token: &token,
        runner_count: pool.runners_per_host,
        runner_memory_gb: pool.runner_ram_gib,
        runner_cpu_limit: &runner_cpu_limit,
        tiered: true,
        strict_heavy_pool: false,
        resource_monitoring: true,
    };
    let script = crate::github::render_startup_script(&startup_params, patch.as_ref())
        .map_err(|e| format!("startup script render failed: {}", e))?;

    let vm_cfg = crate::gcp::RunnerVmConfig {
        instance_name: &host_name,
        machine_type: &pool.machine_type,
        zone: &pool.zone,
        target: &pool.target,
        runner_prefix: rp::POOL_RUNNER_PREFIX,
        startup_script: &script,
        patch_sha256: &patch_sha,
        patch_json: &patch_json,
        runner_1_jitconfig: None,
        runner_2_jitconfig: None,
        source_image: None,
        golden_image_family: None,
        // The machine series picks the disk type (C4A, C4D, N4, N4A and N4D take only Hyperdisk).
        boot_disk_type: None,
    };
    let mut req = crate::gcp::build_pool_runner_vm_request(project, &vm_cfg)
        .map_err(|e| format!("VM request invalid: {}", e))?;
    for item in req.metadata.items.iter_mut() {
        if item.key == "spot-runner-count" {
            item.value = pool.runners_per_host.to_string();
        }
    }
    req.metadata.items.push(crate::gcp::GceMetadataItem {
        key: rp::POOL_METADATA_KEY.to_string(),
        value: pool.id.clone(),
    });
    req.labels
        .insert(rp::POOL_METADATA_KEY.to_string(), pool.id.clone());

    let op = gcp
        .insert_instance(project, &pool.zone, &req, None, now)
        .await
        .map_err(|e| format!("VM create failed: {}", e))?;
    // An insert can fail inside the operation (no capacity, quota) after the call succeeded.
    if op.status.eq_ignore_ascii_case("DONE") {
        if let Some(err) = op.error.as_ref() {
            return Err(launch_operation_error(&pool.zone, err));
        }
    }
    Ok((host_name, op.name.filter(|n| !n.is_empty())))
}

/// Deletes one pool host: its runner registrations first, then the VM. Returns false (and keeps the
/// VM) when GitHub refuses a registration, which means the runner took a job since the list.
#[allow(clippy::too_many_arguments)]
async fn retire_pool_host<G, H>(
    gcp: &G,
    gh: &H,
    project: &str,
    pool: &crate::runner_pools::RunnerPool,
    host: &SimpleGceInstance,
    pool_runners: &[&SimpleGitHubRunner],
    runner_target_map: &std::collections::HashMap<u64, String>,
    now: u64,
    cleaned_runners: &mut Vec<String>,
    cleaned_vms: &mut Vec<String>,
) -> bool
where
    G: GcpReconcilerClient,
    H: GitHubReconcilerClient,
{
    let mut unregistered = true;
    for r in pool_runners
        .iter()
        .filter(|r| r.name.contains(host.name.as_str()))
    {
        let path = runner_target_map
            .get(&r.id)
            .cloned()
            .unwrap_or_else(|| crate::runner_pools::target_api_path(&pool.target));
        if gh.delete_runner(&path, r.id).await.is_ok() {
            cleaned_runners.push(r.name.clone());
        } else {
            unregistered = false;
        }
    }
    if !unregistered {
        return false;
    }
    if gcp
        .delete_instance(project, host.zone_short(), &host.name, now)
        .await
        .is_ok()
    {
        cleaned_vms.push(host.name.clone());
        return true;
    }
    false
}

/// How long a pool waits on an unfinished create operation before it launches again.
const POOL_LAUNCH_OPERATION_WAIT_SECS: u64 = 30 * 60;

/// Records why a pool's launch failed; the time changes only when the reason does.
fn set_pool_error(status: &mut crate::runner_pools::RunnerPoolStatus, reason: &str, now: u64) {
    if status.last_error.as_deref() != Some(reason) {
        status.last_error_at = Some(now);
    }
    status.last_error = Some(reason.to_string());
}

/// Describes a failed GCE operation's `error` object, such as
/// `{"errors":[{"code":"ZONE_RESOURCE_POOL_EXHAUSTED","message":"..."}]}`, in one short line.
fn launch_operation_error(zone: &str, error: &serde_json::Value) -> String {
    let parts: Vec<String> = error
        .get("errors")
        .and_then(|e| e.as_array())
        .map(|errors| {
            errors
                .iter()
                .take(2)
                .map(|e| {
                    let code = e.get("code").and_then(|c| c.as_str()).unwrap_or("");
                    let message = e.get("message").and_then(|m| m.as_str()).unwrap_or("");
                    match (code.is_empty(), message.is_empty()) {
                        (false, false) => format!("{}: {}", code, message),
                        (false, true) => code.to_string(),
                        (true, false) => message.to_string(),
                        (true, true) => "unknown error".to_string(),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let detail = if parts.is_empty() {
        "unknown error".to_string()
    } else {
        parts.join("; ")
    };
    let mut line = format!("VM create failed in {}: {}", zone, detail);
    if line.chars().count() > 300 {
        line = line.chars().take(297).collect::<String>() + "...";
    }
    line
}

// ============================================================================
// Core Reconciliation Runner
// ============================================================================

pub async fn run_reconciliation<K, G, H>(
    kv: &K,
    gcp: &G,
    gh: &H,
    now: u64,
) -> Result<ReconciliationReport, ReconcilerError>
where
    K: KvStoreBackend,
    G: GcpReconcilerClient,
    H: GitHubReconcilerClient,
{
    // 1. Concurrency Lease Check (240s TTL)
    {
        let mut lease_guard = RECONCILER_LEASE.lock().unwrap();
        if let Some(expires_at) = *lease_guard {
            if now < expires_at {
                return Ok(ReconciliationReport {
                    tick: TICK_COUNTER.load(Ordering::SeqCst),
                    status: "skipped_lease_active".to_string(),
                    launched_hosts: vec![],
                    cleaned_vms: vec![],
                    cleaned_runners: vec![],
                    snapshot_written: false,
                    kv_puts: TOTAL_KV_PUTS.load(Ordering::SeqCst),
                    held_floor_targets: vec![],
                });
            }
        }
        *lease_guard = Some(now + RECONCILER_LEASE_TTL_SECS);
    }

    let tick = TICK_COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
    let (mut bundle, _) = load_state(kv, now).await?;
    let project = bundle.state.project.clone();
    let org = bundle.state.org.clone();

    // 2. Query Current GCP & GitHub Fleet State
    let (instances, gcp_list_succeeded) = match gcp.list_instances(&project, now).await {
        Ok(inst) => {
            let fi = serde_json::json!({
                "source": "gce",
                "last_success_at": crate::state::chrono_iso(now),
                "last_success_epoch": now,
                "stale": false,
                "stale_reason": serde_json::Value::Null,
                "last_error": serde_json::Value::Null
            });
            bundle.state.fleet_inventory = fi.clone();
            if let Some(ref mut ov) = bundle.state.overview {
                if let Some(obj) = ov.as_object_mut() {
                    obj.insert("fleet_inventory".to_string(), fi.clone());
                    if let Some(iv) = obj
                        .get_mut("instances_view")
                        .and_then(|v| v.as_object_mut())
                    {
                        iv.insert("fleet_inventory".to_string(), fi);
                    }
                }
            }
            (inst, true)
        }
        Err(_) => (Vec::new(), false),
    };

    let controlled_targets = if bundle.state.controlled_targets.is_empty() {
        controlled_targets()
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    } else {
        bundle.state.controlled_targets.clone()
    };

    // Runner pools have their own KV key, read fresh every tick, so a pool an administrator just
    // created or removed is acted on in this tick. If it can't be read, pools are left alone.
    let (runner_pools, pools_loaded) = match crate::runner_pools::load_pools(kv).await {
        Ok(pools) => (pools, true),
        Err(_) => (Vec::new(), false),
    };

    // Build target-aware list of API targets used for provisioning
    let mut target_paths = vec![format!("orgs/{}", org)];
    for target in controlled_targets
        .iter()
        .chain(runner_pools.iter().map(|p| &p.target))
    {
        let path = if target.contains('/') {
            format!("repos/{}", target)
        } else {
            format!("orgs/{}", target)
        };
        if !target_paths.contains(&path) {
            target_paths.push(path);
        }
    }

    // Query runners across every target used for provisioning
    let mut runners: Vec<SimpleGitHubRunner> = Vec::new();
    let mut runner_target_map: std::collections::HashMap<u64, String> =
        std::collections::HashMap::new();

    let mut listed_target_paths: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for target_path in &target_paths {
        if let Ok(target_runners) = gh.list_runners(target_path).await {
            listed_target_paths.insert(target_path.clone());
            for r in target_runners {
                if !runner_target_map.contains_key(&r.id) {
                    runner_target_map.insert(r.id, target_path.clone());
                    runners.push(r);
                }
            }
        }
    }

    // Sum queued jobs backlog across controlled targets
    let mut queued_jobs = 0u32;
    let mut backlog_known = true;
    for target in &controlled_targets {
        let (owner, repo) = if target.contains('/') {
            let mut parts = target.splitn(2, '/');
            (parts.next().unwrap_or(&org), parts.next().unwrap_or(target))
        } else {
            (org.as_str(), "oxidex")
        };
        match gh.count_queued_jobs(owner, repo).await {
            Ok(count) => {
                queued_jobs += count;
            }
            Err(_) => {
                // If counting queued jobs fails for a target (e.g. rate limit, 403, or outage),
                // mark backlog as unknown so backlog scale-up is suppressed, but continue
                // independent fleet maintenance (terminated VM cleanup, launch tracking, floor targets).
                backlog_known = false;
            }
        }
    }

    let mut cleaned_vms = Vec::new();
    let mut cleaned_runners = Vec::new();
    let mut launched_hosts = Vec::new();
    let mut held_floor_targets: Vec<String> = Vec::new();

    // 3. Process Injected Test Terminated VMs
    {
        let mut injected_vms = INJECTED_TERMINATED_VMS.lock().unwrap();
        if !injected_vms.is_empty() {
            cleaned_vms.extend(injected_vms.clone());
            injected_vms.clear();
        }
    }

    // 4. Preempted VM Cleanup (TERMINATED GCE instances). Deleting also deletes the VM's disks, so
    // this only touches the fleet's own VMs: another VM in the project may simply be stopped.
    for inst in &instances {
        if inst.status.eq_ignore_ascii_case("TERMINATED")
            && crate::gcp::is_fleet_instance_name(&inst.name)
        {
            let _ = gcp
                .delete_instance(&project, &inst.zone, &inst.name, now)
                .await;
            cleaned_vms.push(inst.name.clone());
        }
    }

    // 5. Process Injected Test Stale Runners
    {
        let mut injected_runners = INJECTED_STALE_RUNNERS.lock().unwrap();
        if !injected_runners.is_empty() {
            cleaned_runners.extend(injected_runners.clone());
            injected_runners.clear();
        }
    }

    // 6. Stale Runner Registration Cleanup
    let active_vm_names: Vec<&str> = instances
        .iter()
        .filter(|i| !i.status.eq_ignore_ascii_case("TERMINATED"))
        .map(|i| i.name.as_str())
        .collect();

    for runner in &runners {
        if runner.status.eq_ignore_ascii_case("offline")
            && !runner.busy
            && (runner.name.starts_with("oxidex") || runner.name.contains("oxidex-runners"))
        {
            let matches_active = active_vm_names.iter().any(|&vm| runner.name.contains(vm));
            if !matches_active {
                let target_path = runner_target_map
                    .get(&runner.id)
                    .map(|s| s.as_str())
                    .unwrap_or_else(|| &target_paths[0]);
                let _ = gh.delete_runner(target_path, runner.id).await;
                cleaned_runners.push(runner.name.clone());
            }
        }
    }

    // 7. Multi-Tick State Machine Maintenance
    {
        let mut launches = ACTIVE_LAUNCHES.lock().unwrap();
        for op in launches.iter_mut() {
            match op.phase {
                LaunchPhase::Creating => {
                    if let Some(inst) = instances.iter().find(|i| i.name == op.host_name) {
                        op.instance_id = inst.id.clone();
                        if inst.status.eq_ignore_ascii_case("RUNNING") {
                            op.phase = LaunchPhase::Booting;
                        }
                    } else if now.saturating_sub(op.started_at) > LAUNCH_TIMEOUT_SECS {
                        op.phase = LaunchPhase::Failed;
                    }
                }
                LaunchPhase::Booting => {
                    let all_online = op.expected_runners.iter().all(|expected| {
                        runners
                            .iter()
                            .any(|r| r.name == *expected && r.status.eq_ignore_ascii_case("online"))
                    });

                    if all_online && !op.expected_runners.is_empty() {
                        op.phase = LaunchPhase::Done;
                        // Scrub startup-script once VM is online
                        if let Some(inst) = instances.iter().find(|i| i.name == op.host_name) {
                            let _ = gcp
                                .scrub_startup_script(
                                    &project,
                                    &op.zone,
                                    &op.host_name,
                                    &inst.metadata,
                                    now,
                                )
                                .await;
                        }
                    } else if let Some(inst) = instances.iter().find(|i| i.name == op.host_name) {
                        if inst.status.eq_ignore_ascii_case("TERMINATED") {
                            op.phase = LaunchPhase::Failed;
                        }
                    } else if now.saturating_sub(op.started_at) > LAUNCH_TIMEOUT_SECS {
                        op.phase = LaunchPhase::Failed;
                    }
                }
                LaunchPhase::Done | LaunchPhase::Failed => {}
            }
        }
        // Retain only in-flight operations
        launches.retain(|op| op.phase == LaunchPhase::Creating || op.phase == LaunchPhase::Booting);
    }

    // 8. Floor Target Keeper (Ensure >= 1 Host Per Target)
    // `min_runners == 0` disables the floor so the fleet can be scaled to zero.
    let floor_enabled = bundle.state.scaling.cicd_runner.min_runners > 0;
    for target in controlled_targets.iter().filter(|_| floor_enabled) {
        let target_slug = target.replace('/', "-").to_lowercase();
        let safe_slug = if target_slug.len() > 24 {
            &target_slug[..24]
        } else {
            &target_slug
        };
        let expected_prefix = format!("oxidex-runners-{}-", safe_slug);
        let delimited_token = format!("-{}-", safe_slug);
        let active_count = instances
            .iter()
            .filter(|i| {
                if i.status.eq_ignore_ascii_case("TERMINATED") {
                    return false;
                }
                if i.name.starts_with("builder-")
                    || i.metadata.get("spot-role") == Some("rust_builder")
                {
                    return false;
                }
                // Runner pool hosts belong to their pool, not to the floor.
                if i.metadata
                    .get(crate::runner_pools::POOL_METADATA_KEY)
                    .is_some()
                {
                    return false;
                }
                if let Some(target_meta) = i
                    .metadata
                    .get("spot-target")
                    .or_else(|| i.metadata.get("spot-runner-target"))
                {
                    return target_meta == *target;
                }
                if !i.name.starts_with(&expected_prefix) && !i.name.contains(&delimited_token) {
                    return false;
                }
                for other in &controlled_targets {
                    if other != target && other.starts_with(target) && other.contains('/') {
                        let other_slug = other.replace('/', "-").to_lowercase();
                        let other_safe = if other_slug.len() > 24 {
                            &other_slug[..24]
                        } else {
                            &other_slug
                        };
                        let other_prefix = format!("oxidex-runners-{}-", other_safe);
                        let other_delim = format!("-{}-", other_safe);
                        if i.name.starts_with(&other_prefix) || i.name.contains(&other_delim) {
                            return false;
                        }
                    }
                }
                true
            })
            .count();

        let in_flight = ACTIVE_LAUNCHES
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.target == *target);

        if active_count == 0 && !in_flight {
            let hex_suffix = generate_unique_suffix(now);
            let host_name = format!("oxidex-runners-{}-{}-{}", safe_slug, now, hex_suffix);
            let deployment_id = format!("dep-{}", now);

            // The target's runner patch from the config repo (packages, mounts, ISA, labels). A
            // patch that can't be read holds this target's launch until a later tick: a host
            // without it would serve the target's labels without what its jobs need.
            let fetched_patch = match gh.fetch_target_patch(target).await {
                Ok(p) => p,
                Err(e) => {
                    held_floor_targets.push(format!("{}: runner patch unavailable: {}", target, e));
                    continue;
                }
            };
            if let Some(p) = &fetched_patch {
                // Labels reach the startup script inside single quotes and GitHub's label API.
                if let Some(bad) = p
                    .hardware
                    .isa
                    .iter()
                    .chain(p.hardware.extra_labels.iter())
                    .find(|l| {
                        l.is_empty()
                            || l.len() > 64
                            || !l
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                    })
                {
                    held_floor_targets.push(format!(
                        "{}: runner patch label {:?} is not valid",
                        target, bad
                    ));
                    continue;
                }
                let arch = p.hardware.arch.to_ascii_lowercase();
                if arch != "x86_64" && arch != "amd64" {
                    held_floor_targets.push(format!(
                        "{}: runner patch needs {}, floor hosts are {}",
                        target, p.hardware.arch, DEFAULT_MACHINE_TYPE
                    ));
                    continue;
                }
                if let Some(isa) = missing_floor_host_isa(p) {
                    held_floor_targets.push(format!(
                        "{}: runner patch needs ISA {:?}, floor hosts are {}",
                        target, isa, DEFAULT_MACHINE_TYPE
                    ));
                    continue;
                }
            }
            let manifest_val = match &fetched_patch {
                Some(p) => serde_json::to_value(p).unwrap_or(serde_json::Value::Null),
                None => crate::patch_console::make_valid_manifest_json(target),
            };

            // Mint 2-slot JIT configs with fallback to registration token
            let runner_prefix = "oxidex";
            let mut labels = vec![
                "self-hosted".to_string(),
                "Linux".to_string(),
                "X64".to_string(),
                "spot".to_string(),
                DEFAULT_MACHINE_TYPE.to_string(),
                DEFAULT_ZONE.to_string(),
            ];
            if let Some(p) = &fetched_patch {
                // The patch's ISA and extra labels, so jobs that select them land here. GitHub
                // compares labels without case.
                for label in p.hardware.isa.iter().chain(p.hardware.extra_labels.iter()) {
                    let label = label.trim();
                    if !label.is_empty() && !labels.iter().any(|l| l.eq_ignore_ascii_case(label)) {
                        labels.push(label.to_string());
                    }
                }
            }

            let gh_target = if target.contains('/') {
                format!("repos/{}", target)
            } else {
                format!("orgs/{}", target)
            };
            let runner_group_id = if target == &org || target == "swack-tools" {
                10
            } else {
                1
            };

            let bootstrap = gh
                .mint_2slot_runner_configs(
                    &gh_target,
                    &host_name,
                    runner_prefix,
                    runner_group_id,
                    &labels,
                )
                .await;

            let (reg_token, jit1, jit2) = match bootstrap {
                Ok(RunnerBootstrapConfig::JitConfig {
                    runner_1_jitconfig,
                    runner_2_jitconfig,
                }) => (
                    "".to_string(),
                    Some(runner_1_jitconfig),
                    Some(runner_2_jitconfig),
                ),
                Ok(RunnerBootstrapConfig::RegistrationToken { token }) if !token.is_empty() => {
                    (token, None, None)
                }
                Ok(RunnerBootstrapConfig::RegistrationToken { .. }) => {
                    held_floor_targets.push(format!(
                        "{}: GitHub returned an empty runner registration token",
                        target
                    ));
                    continue;
                }
                Err(e) => {
                    // A host booted without a token never registers and still counts as the floor.
                    held_floor_targets.push(format!(
                        "{}: runner registration token unavailable: {}",
                        target, e
                    ));
                    continue;
                }
            };

            let data_disk_device = crate::gcp::runner_data_disk_device_name(&host_name);
            let startup_params = crate::github::StartupParams {
                disk_device_name: &data_disk_device,
                instance_name: &host_name,
                deployment_id: &deployment_id,
                org: target,
                runner_prefix,
                runner_group: if target == &org || target == "swack-tools" {
                    "swack-runners"
                } else {
                    "default"
                },
                runner_labels: &labels.join(","),
                registration_token: &reg_token,
                runner_count: RUNNERS_PER_HOST,
                runner_memory_gb: RUNNER_RAM_GIB,
                runner_cpu_limit: "7",
                tiered: true,
                strict_heavy_pool: false,
                resource_monitoring: true,
            };

            let patch_sha = crate::patch::compute_canonical_patch_sha256(&manifest_val)
                .unwrap_or_else(|_| {
                    "0000000000000000000000000000000000000000000000000000000000000000".to_string()
                });
            let patch_json_str =
                serde_json::to_string(&manifest_val).unwrap_or_else(|_| "{}".to_string());
            let runner_patch =
                serde_json::from_value::<crate::patch::RunnerPatch>(manifest_val.clone()).ok();

            let rendered_script = match crate::github::render_startup_script(
                &startup_params,
                runner_patch.as_ref(),
            ) {
                Ok(script) => script,
                Err(e) => {
                    // A host without its bootstrap would count as the floor and serve nothing.
                    held_floor_targets
                        .push(format!("{}: startup script render failed: {}", target, e));
                    continue;
                }
            };

            let vm_cfg = crate::gcp::RunnerVmConfig {
                instance_name: &host_name,
                machine_type: DEFAULT_MACHINE_TYPE,
                zone: DEFAULT_ZONE,
                target,
                runner_prefix,
                startup_script: &rendered_script,
                patch_sha256: &patch_sha,
                patch_json: &patch_json_str,
                runner_1_jitconfig: jit1.as_deref(),
                runner_2_jitconfig: jit2.as_deref(),
                source_image: None,
                golden_image_family: None,
                // The machine series picks the disk type (C4D takes only Hyperdisk).
                boot_disk_type: None,
            };

            let req = match crate::gcp::build_spot_runner_vm_request(&project, &vm_cfg) {
                Ok(req) => req,
                Err(e) => {
                    held_floor_targets.push(format!("{}: VM request invalid: {}", target, e));
                    continue;
                }
            };
            if let Err(e) = gcp
                .insert_instance(&project, DEFAULT_ZONE, &req, None, now)
                .await
            {
                held_floor_targets.push(format!("{}: VM create failed: {}", target, e));
                continue;
            }
            launched_hosts.push(host_name.clone());

            ACTIVE_LAUNCHES.lock().unwrap().push(LaunchOperation {
                target: target.clone(),
                host_name: host_name.clone(),
                zone: DEFAULT_ZONE.to_string(),
                machine_type: DEFAULT_MACHINE_TYPE.to_string(),
                phase: LaunchPhase::Creating,
                deployment_id,
                started_at: now,
                instance_id: None,
                expected_runners: vec![
                    format!("{}-{}-1", runner_prefix, host_name),
                    format!("{}-{}-2", runner_prefix, host_name),
                ],
            });
        }
    }

    // 8b. Runner pools (dashboard-launched). Only with a fresh instance list: an empty list after a
    // failed GCE call would look like every host is missing.
    let mut pool_statuses: std::collections::BTreeMap<
        String,
        crate::runner_pools::RunnerPoolStatus,
    > = std::collections::BTreeMap::new();
    let mut finished_pool_removals: Vec<String> = Vec::new();
    // Queued jobs per target, read once per tick for the autoscaling pools that need them.
    let mut queued_by_target: std::collections::HashMap<String, Option<Vec<Vec<String>>>> =
        std::collections::HashMap::new();
    if gcp_list_succeeded && pools_loaded {
        for pool in &runner_pools {
            let mut status = bundle
                .state
                .runner_pool_status
                .get(&pool.id)
                .cloned()
                .unwrap_or_default();
            let hosts: Vec<&SimpleGceInstance> = instances
                .iter()
                .filter(|i| {
                    !i.status.eq_ignore_ascii_case("TERMINATED")
                        && i.metadata.get(crate::runner_pools::POOL_METADATA_KEY)
                            == Some(pool.id.as_str())
                })
                .collect();
            let host_prefix = crate::runner_pools::pool_host_name_prefix(&pool.id);
            let pool_runners: Vec<&SimpleGitHubRunner> = runners
                .iter()
                .filter(|r| r.name.contains(&host_prefix))
                .collect();
            status.hosts_running = hosts.len() as u32;
            status.runners_online = pool_runners
                .iter()
                .filter(|r| r.status.eq_ignore_ascii_case("online"))
                .count() as u32;

            if pool.removing {
                for host in &hosts {
                    if gcp
                        .delete_instance(&project, host.zone_short(), &host.name, now)
                        .await
                        .is_ok()
                    {
                        cleaned_vms.push(host.name.clone());
                    }
                }
                // Busy runners finish their job first; GitHub refuses to remove them.
                let mut runners_left = 0usize;
                for r in &pool_runners {
                    let path = runner_target_map
                        .get(&r.id)
                        .cloned()
                        .unwrap_or_else(|| crate::runner_pools::target_api_path(&pool.target));
                    if !r.busy && gh.delete_runner(&path, r.id).await.is_ok() {
                        cleaned_runners.push(r.name.clone());
                    } else {
                        runners_left += 1;
                    }
                }
                // An unlisted target may still hold registrations, so finish only after a good list.
                let runners_listed = listed_target_paths
                    .contains(&crate::runner_pools::target_api_path(&pool.target));
                // A pool that never started a host has no registrations to wait for.
                let never_launched = status.last_launch_host.is_none();
                if hosts.is_empty() && runners_left == 0 && (runners_listed || never_launched) {
                    finished_pool_removals.push(pool.id.clone());
                }
                pool_statuses.insert(pool.id.clone(), status);
                continue;
            }

            // A create call only queues the VM: GCE reports capacity and quota failures (for
            // example ZONE_RESOURCE_POOL_EXHAUSTED) in the operation, so read it while the host
            // it should have made is still missing.
            let mut launch_pending = false;
            if let Some(op_name) = status.last_launch_op.clone() {
                let host_listed = status
                    .last_launch_host
                    .as_deref()
                    .map(|h| hosts.iter().any(|i| i.name == h))
                    .unwrap_or(false);
                if host_listed {
                    status.last_launch_op = None;
                    status.last_error = None;
                    status.last_error_at = None;
                } else {
                    match gcp
                        .get_zone_operation(&project, &pool.zone, &op_name, now)
                        .await
                    {
                        Ok(Some(op)) if op.status.eq_ignore_ascii_case("DONE") => {
                            status.last_launch_op = None;
                            match op.error.as_ref() {
                                Some(err) => {
                                    let reason = launch_operation_error(&pool.zone, err);
                                    set_pool_error(&mut status, &reason, now);
                                    held_floor_targets.push(format!(
                                        "pool {} ({}): {}",
                                        pool.id, pool.target, reason
                                    ));
                                }
                                None => {
                                    status.last_error = None;
                                    status.last_error_at = None;
                                }
                            }
                        }
                        // Still running: wait for it rather than start a second host for the same
                        // slot, unless it has run for far longer than a create takes.
                        Ok(Some(_)) => {
                            launch_pending = status
                                .last_launch_at
                                .map(|t| now.saturating_sub(t) < POOL_LAUNCH_OPERATION_WAIT_SECS)
                                .unwrap_or(false);
                        }
                        Ok(None) | Err(_) => status.last_launch_op = None,
                    }
                }
            }

            // Hosts already stopping (deleted last tick, or preempted) don't count.
            let active: Vec<&SimpleGceInstance> = hosts
                .iter()
                .copied()
                .filter(|h| {
                    !["STOPPING", "SUSPENDING", "SUSPENDED"]
                        .iter()
                        .any(|s| h.status.eq_ignore_ascii_case(s))
                })
                .collect();
            // Nothing is deleted without a good runner list, because an empty list would make
            // every host look idle.
            let runners_listed =
                listed_target_paths.contains(&crate::runner_pools::target_api_path(&pool.target));
            let host_busy = |h: &SimpleGceInstance| {
                pool_runners
                    .iter()
                    .any(|r| r.busy && r.name.contains(h.name.as_str()))
            };
            // A host whose runners never came online is still setting up for a while; after that
            // it counts as idle, so a host whose setup failed doesn't run forever.
            let host_booting = |h: &SimpleGceInstance| {
                let online = pool_runners.iter().any(|r| {
                    r.name.contains(h.name.as_str()) && r.status.eq_ignore_ascii_case("online")
                });
                !online
                    && crate::state::parse_launch_epoch_from_name(&h.name).map_or(true, |t| {
                        now.saturating_sub(t) < crate::runner_pools::HOST_BOOT_GRACE_SECS
                    })
            };
            let busy_runners = pool_runners.iter().filter(|r| r.busy).count() as u32;

            // How many hosts the pool wants. A fixed-size pool wants its size. An autoscaling pool
            // wants enough hosts for its busy runners and the queued jobs its runners can take,
            // between its minimum and its size.
            let max_hosts = pool.hosts;
            let mut desired = max_hosts;
            let mut queue_known = true;
            if pool.autoscales() {
                let labels = crate::runner_pools::pool_labels(pool);
                if !queued_by_target.contains_key(&pool.target) {
                    let fetched = gh.queued_job_labels(&pool.target, now).await.ok();
                    queued_by_target.insert(pool.target.clone(), fetched);
                }
                let queued = match queued_by_target.get(&pool.target) {
                    Some(Some(jobs)) => Some(
                        jobs.iter()
                            .filter(|j| crate::runner_pools::job_fits_labels(j, &labels))
                            .count() as u32,
                    ),
                    _ => None,
                };
                queue_known = queued.is_some();
                let rph = pool.runners_per_host.max(1);
                let runners_needed = busy_runners + queued.unwrap_or(0);
                let mut wanted = runners_needed.div_ceil(rph);
                if !queue_known {
                    // Without the queue, keep what's there rather than guess.
                    wanted = wanted.max(active.len() as u32);
                }
                desired = wanted.clamp(pool.min_hosts(), max_hosts);
                status.queued_jobs = queued;
                status.desired_hosts = Some(desired);
                let mut idle_since = std::collections::BTreeMap::new();
                for h in &active {
                    if !host_busy(h) && !host_booting(h) {
                        let since = status.idle_since.get(&h.name).copied().unwrap_or(now);
                        idle_since.insert(h.name.clone(), since);
                    }
                }
                status.idle_since = idle_since;
            } else {
                status.queued_jobs = None;
                status.desired_hosts = None;
                status.idle_since.clear();
            }

            // Scale down: delete hosts above what the pool wants, newest first. A fixed-size pool
            // deletes any idle host; an autoscaling pool deletes hosts above its size the same
            // way, and below that only hosts idle for its idle time. A host's runner registrations
            // go first; if GitHub refuses one (it took a job since the list), the host stays and
            // the next one is tried.
            if active.len() > desired as usize {
                if runners_listed {
                    let idle_secs = u64::from(pool.idle_minutes()) * 60;
                    let mut idle: Vec<&SimpleGceInstance> =
                        active.iter().copied().filter(|h| !host_busy(h)).collect();
                    // Host names end in their launch time, so the newest sort last.
                    idle.sort_by(|a, b| b.name.cmp(&a.name));
                    let over_size = active.len().saturating_sub(max_hosts as usize);
                    let excess = active.len() - desired as usize;
                    let mut deleted = 0usize;
                    for host in idle {
                        if deleted >= excess {
                            break;
                        }
                        let idle_long_enough = status
                            .idle_since
                            .get(&host.name)
                            .map_or(false, |t| now.saturating_sub(*t) >= idle_secs);
                        // Below the pool's size, an autoscaling pool deletes only hosts that sat
                        // idle long enough, and only while it can read the queue.
                        if pool.autoscales()
                            && deleted >= over_size
                            && (!idle_long_enough || !queue_known)
                        {
                            continue;
                        }
                        if retire_pool_host(
                            gcp,
                            gh,
                            &project,
                            pool,
                            host,
                            &pool_runners,
                            &runner_target_map,
                            now,
                            &mut cleaned_runners,
                            &mut cleaned_vms,
                        )
                        .await
                        {
                            deleted += 1;
                            status.idle_since.remove(&host.name);
                        }
                    }
                    if deleted > 0 {
                        status.last_scale_down_at = Some(now);
                    }
                }
                pool_statuses.insert(pool.id.clone(), status);
                continue;
            }

            // After a template change, replace one idle host started before it at a time; the
            // launch below (on a later tick) starts its replacement with the new template. Only a
            // full pool with no host stopping or booting gives one up, so the pool is never more
            // than one host short.
            if let Some(changed_at) = pool.setup_updated_at {
                let settled = hosts.len() as u32 >= desired
                    && hosts.len() == active.len()
                    && !active.iter().any(|h| host_booting(h));
                if runners_listed && !launch_pending && settled {
                    let stale = active.iter().copied().find(|h| {
                        !host_busy(h)
                            && !host_booting(h)
                            && crate::state::parse_launch_epoch_from_name(&h.name)
                                .map_or(false, |t| t < changed_at)
                    });
                    if let Some(host) = stale {
                        if retire_pool_host(
                            gcp,
                            gh,
                            &project,
                            pool,
                            host,
                            &pool_runners,
                            &runner_target_map,
                            now,
                            &mut cleaned_runners,
                            &mut cleaned_vms,
                        )
                        .await
                        {
                            status.idle_since.remove(&host.name);
                            pool_statuses.insert(pool.id.clone(), status);
                            continue;
                        }
                    }
                }
            }

            // One launch per pool per tick: the new host shows in the next tick's instance list.
            // A started create keeps the last error on show until its operation succeeds or the
            // pool is full, because GCE can still refuse the VM after the call returns.
            if (hosts.len() as u32) < desired {
                if !launch_pending {
                    match launch_pool_host(gcp, gh, &project, pool, now).await {
                        Ok((host_name, op_name)) => {
                            status.last_launch_host = Some(host_name.clone());
                            status.last_launch_at = Some(now);
                            status.last_launch_op = op_name;
                            launched_hosts.push(host_name);
                        }
                        Err(reason) => {
                            set_pool_error(&mut status, &reason, now);
                            held_floor_targets
                                .push(format!("pool {} ({}): {}", pool.id, pool.target, reason));
                        }
                    }
                }
            } else {
                status.last_error = None;
                status.last_error_at = None;
            }
            pool_statuses.insert(pool.id.clone(), status);
        }
    }
    // Finished removals leave the pool list now; the statuses saved with the state follow the
    // pools that remain.
    let mut remaining_pools = runner_pools.clone();
    if !finished_pool_removals.is_empty() {
        if let Ok(pools) =
            crate::runner_pools::finish_pool_removals(kv, &finished_pool_removals).await
        {
            remaining_pools = pools;
        } else {
            remaining_pools.retain(|p| !finished_pool_removals.contains(&p.id));
        }
    }
    let pools_changed = gcp_list_succeeded
        && pools_loaded
        && (!finished_pool_removals.is_empty()
            || runner_pools
                .iter()
                .any(|p| pool_statuses.get(&p.id) != bundle.state.runner_pool_status.get(&p.id)));

    // 9. Backlog Scale-Up Policy (Triggered ONLY when queued_jobs >= 20)
    let max_instances = (bundle.state.scaling.cicd_runner.max_runners / RUNNERS_PER_HOST).max(1);
    let current_live = instances
        .iter()
        .filter(|i| {
            !i.status.eq_ignore_ascii_case("TERMINATED")
                && !i.name.starts_with("builder-")
                && i.metadata.get("spot-role") != Some("rust_builder")
                && i.metadata
                    .get(crate::runner_pools::POOL_METADATA_KEY)
                    .is_none()
        })
        .count();

    // `max_runners == 0` disables backlog scale-up entirely.
    if backlog_known
        && bundle.state.scaling.cicd_runner.max_runners > 0
        && queued_jobs >= MIN_QUEUED_JOBS_THRESHOLD
        && current_live < (max_instances as usize)
    {
        let hex_suffix = generate_unique_suffix(now);
        let scale_host = format!("oxidex-runners-scale-{}-{}", now, hex_suffix);
        let deployment_id = format!("dep-scale-{}", now);
        let runner_prefix = "oxidex";
        let labels = vec![
            "self-hosted".to_string(),
            "Linux".to_string(),
            "X64".to_string(),
            "spot".to_string(),
            DEFAULT_MACHINE_TYPE.to_string(),
            DEFAULT_ZONE.to_string(),
        ];

        let bootstrap = gh
            .mint_2slot_runner_configs(
                &format!("orgs/{}", org),
                &scale_host,
                runner_prefix,
                10,
                &labels,
            )
            .await;

        let (reg_token, jit1, jit2) = match bootstrap {
            Ok(RunnerBootstrapConfig::JitConfig {
                runner_1_jitconfig,
                runner_2_jitconfig,
            }) => (
                "".to_string(),
                Some(runner_1_jitconfig),
                Some(runner_2_jitconfig),
            ),
            Ok(RunnerBootstrapConfig::RegistrationToken { token }) => (token, None, None),
            Err(_) => ("".to_string(), None, None),
        };

        let data_disk_device = crate::gcp::runner_data_disk_device_name(&scale_host);
        let startup_params = crate::github::StartupParams {
            disk_device_name: &data_disk_device,
            instance_name: &scale_host,
            deployment_id: &deployment_id,
            org: &org,
            runner_prefix,
            // The org's controller group (ID 10), the same one org floor hosts join.
            runner_group: "swack-runners",
            runner_labels: &labels.join(","),
            registration_token: &reg_token,
            runner_count: RUNNERS_PER_HOST,
            runner_memory_gb: RUNNER_RAM_GIB,
            runner_cpu_limit: "7",
            tiered: true,
            strict_heavy_pool: false,
            resource_monitoring: true,
        };

        let manifest_val = crate::patch_console::make_valid_manifest_json("swack-tools");
        let patch_sha =
            crate::patch::compute_canonical_patch_sha256(&manifest_val).unwrap_or_else(|_| {
                "0000000000000000000000000000000000000000000000000000000000000000".to_string()
            });
        let patch_json_str =
            serde_json::to_string(&manifest_val).unwrap_or_else(|_| "{}".to_string());
        let runner_patch =
            serde_json::from_value::<crate::patch::RunnerPatch>(manifest_val.clone()).ok();

        // A host that can't register (no token) or can't boot (no script) would cost money and serve nothing.
        let rendered_script = if reg_token.is_empty() && jit1.is_none() {
            None
        } else {
            crate::github::render_startup_script(&startup_params, runner_patch.as_ref()).ok()
        };

        let vm_cfg = crate::gcp::RunnerVmConfig {
            instance_name: &scale_host,
            machine_type: DEFAULT_MACHINE_TYPE,
            zone: DEFAULT_ZONE,
            target: "swack-tools",
            runner_prefix,
            startup_script: rendered_script.as_deref().unwrap_or_default(),
            patch_sha256: &patch_sha,
            patch_json: &patch_json_str,
            runner_1_jitconfig: jit1.as_deref(),
            runner_2_jitconfig: jit2.as_deref(),
            source_image: None,
            golden_image_family: None,
            boot_disk_type: None,
        };

        if rendered_script.is_some() {
            if let Ok(req) = crate::gcp::build_spot_runner_vm_request(&project, &vm_cfg) {
                if gcp
                    .insert_instance(&project, DEFAULT_ZONE, &req, None, now)
                    .await
                    .is_ok()
                {
                    launched_hosts.push(scale_host);
                }
            }
        }
    }

    // 9b. Rust Builder Queue Scale-Up Policy (Triggered when queued_rust_builds >= queued_builds_threshold)
    if let Some(cached) = crate::state::get_cached_state(now) {
        if cached.state_version > bundle.state_version {
            bundle.state.rust_builds = cached.state.rust_builds;
            bundle.state_version = cached.state_version;
        }
    }
    let live_builder_names: std::collections::HashSet<String> = instances
        .iter()
        .filter(|i| i.name.starts_with("builder-") && !i.status.eq_ignore_ascii_case("TERMINATED"))
        .map(|i| i.name.clone())
        .collect();
    let recovered_builds = crate::state::recover_orphaned_running_builds_in_state(
        &mut bundle.state,
        if gcp_list_succeeded {
            Some(&live_builder_names)
        } else {
            None
        },
        &cleaned_vms,
        now,
    );
    let queued_rust_builds = crate::state::count_queued_rust_builds(&bundle.state);
    let builder_policy = &bundle.state.scaling.rust_builder;
    let builder_threshold = builder_policy.queued_builds_threshold.max(1);
    let current_live_builders = live_builder_names.len();
    let needs_bootstrap_builder =
        queued_rust_builds > 0 && current_live_builders < (builder_policy.min_instances as usize);
    let needs_threshold_scale_up = queued_rust_builds >= builder_threshold;

    if builder_policy.enable_queue_trigger
        && (needs_bootstrap_builder || needs_threshold_scale_up)
        && current_live_builders < (builder_policy.max_instances as usize)
    {
        let hex_suffix = generate_unique_suffix(now);
        let builder_host = format!("builder-scale-{}-{}", now, hex_suffix);
        let cache_disk_name = format!("{}-cache", builder_host);
        let deployment_id = format!("dep-builder-{}", now);
        let builder_script = bundle
            .state
            .cloud_init_templates
            .iter()
            .find(|t| {
                t.role == "rust_builder"
                    && crate::gcp::is_functional_builder_startup_template(&t.content)
            })
            .map(|t| t.content.as_str())
            .unwrap_or(crate::gcp::RAW_BUILDER_STARTUP_SCRIPT);

        let queue_secret = current_reconciler_session_secret();
        let minted_queue_token =
            crate::auth::mint_builder_queue_token(queue_secret.as_bytes(), &builder_host, now).ok();

        let builder_cfg = crate::gcp::BuilderVmConfig {
            instance_name: &builder_host,
            machine_type: "n4-highcpu-16",
            zone: DEFAULT_ZONE,
            deployment_id: &deployment_id,
            cache_disk_name: &cache_disk_name,
            cache_disk_device_name: &cache_disk_name,
            startup_script_template: builder_script,
            queue_bearer_token: minted_queue_token.as_deref(),
            boot_disk_type: Some("hyperdisk-balanced"),
            cache_disk_type: Some("hyperdisk-balanced"),
        };

        if let Ok(req) = crate::gcp::build_spot_builder_vm_request(&project, &builder_cfg) {
            let _ = gcp
                .insert_instance(&project, DEFAULT_ZONE, &req, None, now)
                .await;
            launched_hosts.push(builder_host);
        }
    }

    // 10. Strict Diff Gating & KV Quota Conservation
    let active_launches = ACTIVE_LAUNCHES.lock().unwrap().clone();
    let current_fingerprint =
        compute_fleet_fingerprint(&instances, &runners, queued_jobs, &active_launches);
    let mut last_fp_guard = LAST_FLEET_FINGERPRINT.lock().unwrap();

    let existing_by_name: std::collections::HashMap<String, InstanceRecord> = bundle
        .state
        .instances
        .iter()
        .map(|inst| (inst.name.clone(), inst.clone()))
        .collect();

    let gce_stop_epochs: std::collections::HashMap<String, u64> = instances
        .iter()
        .filter_map(|i| i.stopped_epoch().map(|ep| (i.name.clone(), ep)))
        .collect();

    let new_instances_view: Vec<InstanceRecord> = if gcp_list_succeeded {
        instances
            .iter()
            .filter(|i| {
                let is_runner = i.name.starts_with("oxidex-runners-");
                let is_builder = i.name.starts_with("builder-");
                (is_runner || is_builder) && !i.status.eq_ignore_ascii_case("TERMINATED")
            })
            .map(|i| {
                let is_builder = i.name.starts_with("builder-");
                let norm_zone = i.zone_short().to_string();
                let norm_region = norm_zone.split('-').take(2).collect::<Vec<_>>().join("-");
                let norm_machine_type = i.machine_type_short().to_string();
                let gce_id = i.id.clone().unwrap_or_else(|| i.name.clone());
                let meta_runner_count = i
                    .metadata
                    .get("spot-runner-count")
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .filter(|&c| c > 0);
                let (inferred_vcpu, inferred_ram_gib) =
                    crate::state::infer_machine_type_vcpu_ram(&norm_machine_type, is_builder);

                if let Some(existing) = existing_by_name.get(&i.name) {
                    let id_changed =
                        !existing.id.is_empty() && !gce_id.is_empty() && existing.id != gce_id;
                    if !id_changed {
                        let mut rec = existing.clone();
                        rec.status = i.status.clone();
                        rec.zone = norm_zone;
                        rec.region = norm_region;
                        rec.machine_type = norm_machine_type;
                        if rec.created_epoch.is_none() {
                            if let Some(ep) = i.started_epoch() {
                                rec.created_epoch = Some(ep);
                                rec.created_at = Some(crate::state::chrono_iso(ep));
                            }
                        }
                        if existing.role == "rust_builder" || is_builder {
                            rec.role = "rust_builder".to_string();
                            rec.vcpu = 16;
                            rec.ram_gib = 32;
                            rec.runners_count = 0;
                            rec.runners_count_known = true;
                            rec.runner_limits_known = true;
                        } else {
                            if meta_runner_count.is_some() {
                                rec.vcpu = inferred_vcpu;
                                rec.ram_gib = inferred_ram_gib;
                            }
                            rec.runners_count = meta_runner_count.unwrap_or(RUNNERS_PER_HOST);
                            rec.runners_count_known = true;
                            rec.runner_limits_known = true;
                        }
                        return rec;
                    }
                }
                let launch_epoch = i.started_epoch();
                let created_at = launch_epoch.map(crate::state::chrono_iso);
                InstanceRecord {
                    id: gce_id,
                    name: i.name.clone(),
                    zone: norm_zone,
                    region: norm_region,
                    machine_type: norm_machine_type,
                    status: i.status.clone(),
                    role: if is_builder {
                        "rust_builder".to_string()
                    } else {
                        "cicd_runner".to_string()
                    },
                    vcpu: inferred_vcpu,
                    ram_gib: inferred_ram_gib,
                    runners_count: if is_builder {
                        0
                    } else {
                        meta_runner_count.unwrap_or(RUNNERS_PER_HOST)
                    },
                    runners_count_known: true,
                    runner_limits_known: true,
                    created_at,
                    created_epoch: launch_epoch,
                }
            })
            .collect()
    } else {
        bundle.state.instances_view.clone()
    };

    let overview_changed = if gcp_list_succeeded {
        if let Some(ref mut ov) = bundle.state.overview {
            let ledger_changed = crate::state::reconcile_overview_instances_ledger(
                ov,
                &bundle.state.instances,
                &new_instances_view,
                &gce_stop_epochs,
                true,
                now,
            );
            let targets_changed = apply_gce_instance_targets_to_overview(ov, &instances);
            ledger_changed || targets_changed
        } else {
            false
        }
    } else {
        false
    };

    let has_mutations = !cleaned_vms.is_empty()
        || !cleaned_runners.is_empty()
        || !launched_hosts.is_empty()
        || recovered_builds > 0
        || overview_changed
        || pools_changed
        || (last_fp_guard.as_ref() != Some(&current_fingerprint));

    let heartbeat_elapsed = now.saturating_sub(bundle.written_at) >= HEARTBEAT_INTERVAL_SECS;

    let snapshot_written = if has_mutations || heartbeat_elapsed {
        if gcp_list_succeeded {
            // Sync instances_view with active instances while preserving dedicated builders
            bundle.state.instances_view = new_instances_view.clone();
            // Synchronize state.instances with live instances_view for unified action inventory
            bundle.state.instances = new_instances_view;
        }

        if backlog_known {
            bundle.state.scaling_telemetry.queued_jobs = queued_jobs;
        }
        bundle.state.scaling_telemetry.current_runners = runners
            .iter()
            .filter(|r| r.status.eq_ignore_ascii_case("online"))
            .count() as u32;
        if let Some(cached) = crate::state::get_cached_state(now) {
            if cached.state_version > bundle.state_version {
                bundle.state.rust_builds = cached.state.rust_builds;
                bundle.state_version = cached.state_version;
            }
        }
        if bundle.state.rust_builds.get("queue").is_some() {
            let _ = crate::state::evaluate_rust_builder_queue_scaling(&mut bundle.state, now);
        }
        // Pool definitions live under their own key; only the statuses go in this blob.
        if pools_loaded {
            crate::runner_pools::merge_pool_statuses(
                &mut bundle.state,
                &remaining_pools,
                &pool_statuses,
            );
        }
        bundle.state.updated_at = now;

        save_state(kv, &mut bundle, now).await?;
        *last_fp_guard = Some(current_fingerprint);
        TOTAL_KV_PUTS.fetch_add(1, Ordering::SeqCst);
        true
    } else {
        // Diff-gated: strictly ZERO writes to SPOT_KV!
        false
    };

    // Release concurrency lease
    *RECONCILER_LEASE.lock().unwrap() = None;

    Ok(ReconciliationReport {
        tick,
        status: "reconciled".to_string(),
        launched_hosts,
        cleaned_vms,
        cleaned_runners,
        snapshot_written,
        kv_puts: TOTAL_KV_PUTS.load(Ordering::SeqCst),
        held_floor_targets,
    })
}
