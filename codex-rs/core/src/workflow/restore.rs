//! Rebuild run handles without starting executors. A previous process cannot
//! vouch for still-running agents, so an active run becomes interrupted.
use super::super::registry::read_trusted_source;
use super::super::store::ManifestEntry;
use super::*;

impl WorkflowManager {
    pub(super) fn restore(&self) {
        let load = match self.store.load_manifest() {
            Ok(load) => load,
            Err(error) => {
                tracing::warn!(%error, "could not restore workflow manifest");
                return;
            }
        };
        for entry in load.manifest.runs {
            if let Err(error) = self.restore_run(&entry, load.recovered) {
                tracing::warn!(%error, run_id = %entry.run_id, "could not restore workflow run");
            }
        }
    }

    fn restore_run(
        &self,
        entry: &ManifestEntry,
        recovered: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let id = &entry.run_id;
        self.paths.run_dir(id)?;
        let layout = self.store.run_layout(id)?;
        // Never follow a script path supplied by a manifest.
        let (script, args, effort, builtin) = if let Some(digest) = &entry.launch_digest {
            let launch = layout.frozen_launch(digest)?;
            (launch.script, launch.args, launch.effort, launch.builtin)
        } else {
            // Previous manifests only have the human-readable projections.
            (
                read_trusted_source(&layout.script_path())?,
                serde_json::from_str(&read_trusted_source(&layout.args_path())?)?,
                read_trusted_source(&layout.effort_path())
                    .ok()
                    .filter(|v| !v.is_empty()),
                false,
            )
        };
        let mut state = self
            .store
            .read_state(id)?
            .unwrap_or_else(|| RunState::new(entry.status, None, entry.updated_at_ms));
        if recovered || entry.status == RunStatus::Interrupted {
            state.status = entry.status;
        }
        let revision = state.revision;
        let updated_at_ms = state.updated_at_ms;
        let mut tracker = Tracker::new(
            id,
            &entry.display_name,
            &entry.objective,
            Vec::new(),
            state.agent_budget,
            entry.foreground,
            entry.created_at_ms,
        );
        tracker.restore(state);
        let changed = tracker.revision() != revision || tracker.status() != entry.status;
        let handle = Arc::new(RunHandle {
            run_id: id.clone(),
            display_name: entry.display_name.clone(),
            allow_fork_context: builtin && builtin_script(&script),
            script_path: layout.script_path(),
            script,
            effort,
            args,
            cancel: Mutex::new(CancellationToken::new()),
            execution: tokio::sync::Mutex::new(()),
            tracker: Arc::new(Mutex::new(tracker)),
            names: Mutex::new(TaskNames::default()),
            execution_epoch: AtomicU64::new(0),
        });
        lock(&self.runs).insert(id.clone(), handle.clone());
        if changed {
            self.persist_state(&handle, updated_at_ms);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "restore_tests.rs"]
mod tests;
