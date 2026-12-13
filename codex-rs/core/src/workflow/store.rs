//! Session manifest, run directory layout, and state persistence.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use super::persist;
use super::persist::PersistError;
use super::tracker::AgentRow;
use super::tracker::RunStatus;

pub(crate) const MANIFEST_VERSION: u8 = 4;
pub(crate) const MAX_MANIFEST_BYTES: u64 = 512 * 1024;
pub(crate) const MAX_SCRIPT_BYTES: usize = 1_048_576;
pub(crate) const MAX_ARGS_BYTES: usize = 1_048_576;
pub(crate) const MAX_EFFORT_BYTES: usize = 1_024;
pub(crate) const MAX_STATE_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_SCRATCH_FILE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_SCRATCH_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_SCRATCH_FILES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ManifestEntry {
    pub run_id: String,
    pub display_name: String,
    pub objective: String,
    pub status: RunStatus,
    pub foreground: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub script_path: Option<String>,
    #[serde(default)]
    pub launch_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub version: u8,
    #[serde(default)]
    pub runs: Vec<ManifestEntry>,
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: MANIFEST_VERSION,
            runs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ManifestLoad {
    pub manifest: Manifest,
    /// Set when the on-disk manifest was missing, corrupt, or an unsupported
    /// version. Every non-terminal run is then reported as `interrupted`.
    pub recovered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunState {
    pub status: RunStatus,
    pub revision: u64,
    #[serde(default)]
    pub current_phase: Option<String>,
    #[serde(default)]
    pub phases: Vec<String>,
    pub agents_used: u64,
    #[serde(default)]
    pub agent_budget: Option<u64>,
    #[serde(default)]
    pub result_summary: Option<String>,
    #[serde(default)]
    pub agents: Vec<AgentRow>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub history: Vec<super::tracker::HistoryRow>,
    #[serde(default)]
    pub pause_message: Option<String>,
    #[serde(default)]
    pub last_event_detail: Option<String>,
    #[serde(default)]
    pub usage_incomplete: bool,
    #[serde(default)]
    pub degraded_fields: Vec<String>,
    pub updated_at_ms: u64,
}

impl RunState {
    pub(crate) fn from_snapshot(
        snapshot: &super::tracker::WorkflowSnapshot,
        updated_at_ms: u64,
    ) -> Self {
        Self {
            status: snapshot.status,
            revision: snapshot.revision,
            current_phase: snapshot.current_phase.clone(),
            phases: snapshot.phases.clone(),
            agents_used: snapshot
                .budget
                .spent
                .saturating_add(snapshot.budget.reserved),
            agent_budget: snapshot.budget.total,
            result_summary: snapshot.result_summary.clone(),
            agents: snapshot.agents.clone(),
            elapsed_ms: Some(snapshot.elapsed_ms),
            history: snapshot.history.clone(),
            pause_message: snapshot.pause_message.clone(),
            last_event_detail: snapshot.last_event_detail.clone(),
            usage_incomplete: snapshot.budget.usage_incomplete,
            degraded_fields: snapshot.degraded_fields.clone(),
            updated_at_ms,
        }
    }

    pub(crate) fn new(status: RunStatus, agent_budget: Option<u64>, updated_at_ms: u64) -> Self {
        Self {
            status,
            revision: 0,
            current_phase: None,
            phases: Vec::new(),
            agents_used: 0,
            agent_budget,
            result_summary: None,
            agents: Vec::new(),
            elapsed_ms: None,
            history: Vec::new(),
            pause_message: None,
            last_event_detail: None,
            usage_incomplete: false,
            degraded_fields: Vec::new(),
            updated_at_ms,
        }
    }
}

#[derive(Debug)]
pub(crate) enum StoreError {
    Persist(PersistError),
    InvalidState { path: PathBuf, reason: String },
    ScratchLimit { reason: &'static str },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Persist(error) => write!(f, "{error}"),
            Self::InvalidState { path, reason } => {
                write!(f, "{}: invalid workflow state: {reason}", path.display())
            }
            Self::ScratchLimit { reason } => write!(f, "workflow scratch limit: {reason}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<PersistError> for StoreError {
    fn from(error: PersistError) -> Self {
        Self::Persist(error)
    }
}

// A separate versioned input record protects replay from edits to the three
// human-readable projections. JSON can escape a byte as six ASCII characters.
const MAX_LAUNCH_BYTES: usize = 6 * (MAX_SCRIPT_BYTES + MAX_ARGS_BYTES + MAX_EFFORT_BYTES) + 128;
#[derive(Serialize, Deserialize)]
pub(crate) struct FrozenLaunch {
    #[serde(default)]
    pub builtin: bool,
    pub script: String,
    pub args: serde_json::Value,
    pub effort: Option<String>,
}

/// Paths for one run directory.
#[derive(Debug, Clone)]
pub(crate) struct RunLayout {
    root: PathBuf,
}

impl RunLayout {
    // Reserved for callers that already resolved a run root. Deviation D-13.
    #[allow(dead_code)]
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn frozen_launch(&self, digest: &str) -> Result<FrozenLaunch, StoreError> {
        let path = self.root.join("launch.json");
        let invalid = |reason: String| StoreError::InvalidState {
            path: path.clone(),
            reason,
        };
        let bytes = read_record(&path, MAX_LAUNCH_BYTES as u64)?
            .ok_or_else(|| invalid("missing frozen launch".into()))?;
        if format!("{:x}", Sha256::digest(&bytes)) != digest {
            return Err(invalid("frozen launch checksum mismatch".into()));
        }
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))
    }

    pub(crate) fn script_path(&self) -> PathBuf {
        self.root.join("script.rhai")
    }

    pub(crate) fn args_path(&self) -> PathBuf {
        self.root.join("args.json")
    }

    pub(crate) fn effort_path(&self) -> PathBuf {
        self.root.join("effort")
    }

    pub(crate) fn state_path(&self) -> PathBuf {
        self.root.join("state.json")
    }

    #[allow(dead_code)]
    pub(crate) fn journal_path(&self) -> PathBuf {
        self.root.join("journal.jsonl")
    }

    pub(crate) fn scratch_dir(&self) -> PathBuf {
        self.root.join("scratch")
    }

    pub(crate) fn scratch_path(&self, name: &str) -> Result<PathBuf, StoreError> {
        persist::validate_file_name(name)?;
        Ok(self.scratch_dir().join(name))
    }
}

/// Session-level workflow store.
#[derive(Debug, Clone)]
pub(crate) struct Store {
    session_root: PathBuf,
    manifest_lock: Arc<Mutex<()>>,
}

impl Store {
    pub(crate) fn new(session_root: PathBuf) -> Self {
        Self {
            session_root,
            manifest_lock: Arc::default(),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn session_root(&self) -> &Path {
        &self.session_root
    }

    pub(crate) fn manifest_path(&self) -> PathBuf {
        self.session_root.join("manifest.json")
    }

    pub(crate) fn run_layout(&self, run_id: &str) -> Result<RunLayout, StoreError> {
        persist::validate_file_name(run_id)?;
        Ok(RunLayout::new(self.session_root.join(run_id)))
    }

    /// Load v4. A corrupt file or unknown version is reported as `recovered`
    /// with every non-terminal run marked `interrupted`.
    pub(crate) fn load_manifest(&self) -> Result<ManifestLoad, StoreError> {
        let path = self.manifest_path();
        let Some(bytes) = read_record(&path, MAX_MANIFEST_BYTES)? else {
            return Ok(ManifestLoad {
                manifest: Manifest::default(),
                recovered: false,
            });
        };
        match serde_json::from_slice::<Manifest>(&bytes) {
            Ok(mut manifest) if manifest.version == MANIFEST_VERSION => {
                manifest.runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
                Ok(ManifestLoad {
                    manifest,
                    recovered: false,
                })
            }
            Ok(mut manifest) => {
                recover(&mut manifest);
                recovered_load(manifest)
            }
            Err(_) => recovered_load(Manifest::default()),
        }
    }

    pub(crate) fn save_manifest(&self, manifest: &Manifest) -> Result<(), StoreError> {
        let mut manifest = manifest.clone();
        manifest.version = MANIFEST_VERSION;
        manifest.runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        let bytes =
            serde_json::to_vec_pretty(&manifest).map_err(|error| StoreError::InvalidState {
                path: self.manifest_path(),
                reason: error.to_string(),
            })?;
        let max = usize::try_from(MAX_MANIFEST_BYTES).unwrap_or(usize::MAX);
        persist::atomic_write(&self.manifest_path(), &bytes, max)?;
        Ok(())
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_run(
        &self,
        run_id: &str,
        display_base: &str,
        objective: &str,
        script: &str,
        args_json: &str,
        effort: Option<&str>,
        created_at_ms: u64,
    ) -> Result<RunLayout, StoreError> {
        self.create_run_with_origin(
            run_id,
            display_base,
            objective,
            script,
            args_json,
            effort,
            false,
            created_at_ms,
        )
    }

    /// Freeze script, args, and effort with create-only semantics.
    // The run layout needs every frozen field; grouping them into a struct
    // would duplicate the caller-side launch records.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_run_with_origin(
        &self,
        run_id: &str,
        display_base: &str,
        objective: &str,
        script: &str,
        args_json: &str,
        effort: Option<&str>,
        builtin: bool,
        created_at_ms: u64,
    ) -> Result<RunLayout, StoreError> {
        let layout = self.run_layout(run_id)?;
        std::fs::create_dir_all(layout.root()).map_err(|source| {
            StoreError::Persist(PersistError::Io {
                path: layout.root().to_path_buf(),
                source,
            })
        })?;
        persist::create_new(&layout.script_path(), script.as_bytes(), MAX_SCRIPT_BYTES)?;
        persist::create_new(&layout.args_path(), args_json.as_bytes(), MAX_ARGS_BYTES)?;
        persist::create_new(
            &layout.effort_path(),
            effort.unwrap_or_default().as_bytes(),
            MAX_EFFORT_BYTES,
        )?;
        let launch_path = layout.root().join("launch.json");
        let invalid = |error: serde_json::Error| StoreError::InvalidState {
            path: launch_path.clone(),
            reason: error.to_string(),
        };
        let launch = FrozenLaunch {
            builtin,
            script: script.to_owned(),
            args: serde_json::from_str(args_json).map_err(&invalid)?,
            effort: effort.map(str::to_owned),
        };
        let bytes = serde_json::to_vec(&launch).map_err(invalid)?;
        persist::create_new(&launch_path, &bytes, MAX_LAUNCH_BYTES)?;
        let launch_digest = Some(format!("{:x}", Sha256::digest(&bytes)));
        std::fs::create_dir_all(layout.scratch_dir()).map_err(|source| {
            StoreError::Persist(PersistError::Io {
                path: layout.scratch_dir(),
                source,
            })
        })?;

        let _guard = self
            .manifest_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut manifest = self.load_manifest()?.manifest;
        let display_name = unique_display_name(&manifest, display_base);
        manifest.runs.push(ManifestEntry {
            run_id: run_id.to_string(),
            display_name,
            objective: objective.to_string(),
            status: RunStatus::Active,
            foreground: true,
            created_at_ms,
            updated_at_ms: created_at_ms,
            launch_digest,
            script_path: Some(layout.script_path().display().to_string()),
        });
        self.save_manifest(&manifest)?;
        Ok(layout)
    }

    pub(crate) fn write_state(&self, run_id: &str, state: &RunState) -> Result<(), StoreError> {
        let layout = self.run_layout(run_id)?;
        let bytes = serde_json::to_vec_pretty(state).map_err(|error| StoreError::InvalidState {
            path: layout.state_path(),
            reason: error.to_string(),
        })?;
        let max = usize::try_from(MAX_STATE_BYTES).unwrap_or(usize::MAX);
        persist::atomic_write(&layout.state_path(), &bytes, max)?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn read_state(&self, run_id: &str) -> Result<Option<RunState>, StoreError> {
        let layout = self.run_layout(run_id)?;
        let Some(bytes) = read_record(&layout.state_path(), MAX_STATE_BYTES)? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| StoreError::InvalidState {
                path: layout.state_path(),
                reason: error.to_string(),
            })
    }

    pub(crate) fn update_manifest_status(
        &self,
        run_id: &str,
        status: RunStatus,
        updated_at_ms: u64,
    ) -> Result<(), StoreError> {
        let _guard = self
            .manifest_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut manifest = self.load_manifest()?.manifest;
        let entry = manifest
            .runs
            .iter_mut()
            .find(|entry| entry.run_id == run_id)
            .ok_or_else(|| StoreError::InvalidState {
                path: self.manifest_path(),
                reason: format!("missing workflow run {run_id}"),
            })?;
        entry.status = status;
        entry.updated_at_ms = updated_at_ms;
        self.save_manifest(&manifest)
    }

    pub(crate) fn write_scratch(
        &self,
        run_id: &str,
        name: &str,
        content: &str,
    ) -> Result<PathBuf, StoreError> {
        let layout = self.run_layout(run_id)?;
        let path = layout.scratch_path(name)?;
        std::fs::create_dir_all(layout.scratch_dir()).map_err(|source| {
            StoreError::Persist(PersistError::Io {
                path: layout.scratch_dir(),
                source,
            })
        })?;
        persist::ensure_within(&layout.scratch_dir(), &path)?;
        let (files, total) = scratch_usage(&layout.scratch_dir())?;
        let existing = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        let incoming = u64::try_from(content.len()).unwrap_or(u64::MAX);
        if existing == 0 && files >= MAX_SCRATCH_FILES as u64 {
            return Err(StoreError::ScratchLimit {
                reason: "too many scratch files",
            });
        }
        if total.saturating_sub(existing).saturating_add(incoming) > MAX_SCRATCH_TOTAL_BYTES {
            return Err(StoreError::ScratchLimit {
                reason: "scratch total size exceeded",
            });
        }
        persist::atomic_write(&path, content.as_bytes(), MAX_SCRATCH_FILE_BYTES)?;
        Ok(path)
    }

    pub(crate) fn read_scratch(&self, run_id: &str, name: &str) -> Result<String, StoreError> {
        let layout = self.run_layout(run_id)?;
        let path = layout.scratch_path(name)?;
        persist::ensure_within(&layout.scratch_dir(), &path)?;
        persist::reject_symlink(&path)?;
        std::fs::read_to_string(&path)
            .map_err(|source| StoreError::Persist(PersistError::Io { path, source }))
    }
}

pub(super) fn read_record(path: &Path, max: u64) -> Result<Option<Vec<u8>>, StoreError> {
    persist::reject_symlink(path)?;
    let io = |source| {
        StoreError::Persist(PersistError::Io {
            path: path.to_owned(),
            source,
        })
    };
    let metadata = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(error)),
    };
    if !metadata.is_file() || metadata.len() > max {
        return Err(StoreError::InvalidState {
            path: path.to_owned(),
            reason: "expected a bounded regular file".into(),
        });
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(io)?
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > max {
        return Err(StoreError::InvalidState {
            path: path.to_owned(),
            reason: "record exceeds size limit".into(),
        });
    }
    Ok(Some(bytes))
}

fn recover(manifest: &mut Manifest) -> bool {
    manifest.version = MANIFEST_VERSION;
    for entry in &mut manifest.runs {
        if !entry.status.is_terminal() {
            entry.status = RunStatus::Interrupted;
        }
    }
    true
}

fn recovered_load(mut manifest: Manifest) -> Result<ManifestLoad, StoreError> {
    let _ = recover(&mut manifest);
    Ok(ManifestLoad {
        manifest,
        recovered: true,
    })
}

fn unique_display_name(manifest: &Manifest, base: &str) -> String {
    let base = base.trim();
    let base = if base.is_empty() { "workflow" } else { base };
    let base = base.chars().take(48).collect::<String>();
    let used: BTreeSet<&str> = manifest
        .runs
        .iter()
        .map(|entry| entry.display_name.as_str())
        .collect();
    if !used.contains(base.as_str()) {
        return base;
    }
    for suffix in 2u32.. {
        let candidate = format!("{base}-{suffix}");
        if !used.contains(candidate.as_str()) {
            return candidate;
        }
    }
    base
}

fn scratch_usage(dir: &Path) -> Result<(u64, u64), StoreError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(source) => {
            return Err(StoreError::Persist(PersistError::Io {
                path: dir.to_path_buf(),
                source,
            }));
        }
    };
    let mut files = 0u64;
    let mut total = 0u64;
    for entry in entries {
        let entry = entry.map_err(|source| {
            StoreError::Persist(PersistError::Io {
                path: dir.to_path_buf(),
                source,
            })
        })?;
        let meta = entry.metadata().map_err(|source| {
            StoreError::Persist(PersistError::Io {
                path: entry.path(),
                source,
            })
        })?;
        if meta.is_file() {
            files += 1;
            total = total.saturating_add(meta.len());
        }
    }
    Ok((files, total))
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
