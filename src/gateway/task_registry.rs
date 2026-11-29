//! Centralized registry for gateway background tasks.
//!
//! Replaces the ad-hoc `Mutex<Vec<JoinHandle<()>>>` trackers in [`Gateway`]
//! with named tasks. Tasks are stored either as ownable [`JoinHandle`]s (for
//! workers that need graceful await at shutdown) or as [`AbortHandle`]s (for
//! fire-and-forget loops whose ownership remains with a subsystem struct).

use std::collections::HashMap;

use tokio::sync::RwLock;
use tokio::task::{AbortHandle, JoinHandle};
use tracing::debug;

/// A tracked background task.
#[derive(Debug)]
pub enum Task {
    /// A task whose [`JoinHandle`] is owned by the registry. Used for workers
    /// that shutdown needs to await with a timeout.
    Join(JoinHandle<()>),
    /// A cloneable abort handle for a task whose [`JoinHandle`] is kept
    /// elsewhere (e.g. on `DeviceInit`, `PerceptionInit`, `ControlInit`).
    Abort(AbortHandle),
}

impl Task {
    /// Abort this task, consuming the variant in the process.
    pub fn abort(self) {
        match self {
            Task::Join(handle) => handle.abort(),
            Task::Abort(handle) => handle.abort(),
        }
    }
}

/// Registry of named background tasks.
#[derive(Debug, Default)]
pub struct TaskRegistry {
    tasks: RwLock<HashMap<String, Task>>,
}

impl TaskRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            tasks: RwLock::new(HashMap::new()),
        }
    }

    /// Insert a [`JoinHandle`]-owned task.
    ///
    /// If a task with the same name already exists, the old task is aborted
    /// and replaced.
    pub async fn insert_join(&self, name: impl Into<String>, handle: JoinHandle<()>) {
        let name = name.into();
        let mut tasks = self.tasks.write().await;
        if let Some(old) = tasks.remove(&name) {
            debug!("Aborting previous task '{}' before replacement", name);
            old.abort();
        }
        tasks.insert(name, Task::Join(handle));
    }

    /// Register the [`AbortHandle`] of a task whose [`JoinHandle`] is kept
    /// elsewhere.
    pub async fn insert_abort(&self, name: impl Into<String>, handle: &JoinHandle<()>) {
        let name = name.into();
        let mut tasks = self.tasks.write().await;
        if let Some(old) = tasks.remove(&name) {
            debug!("Aborting previous task '{}' before replacement", name);
            old.abort();
        }
        tasks.insert(name, Task::Abort(handle.abort_handle()));
    }

    /// Abort and remove a single task by name.
    pub async fn abort(&self, name: &str) {
        if let Some(task) = self.tasks.write().await.remove(name) {
            task.abort();
        }
    }

    /// Returns true if a task with the given name is registered.
    pub async fn contains(&self, name: &str) -> bool {
        self.tasks.read().await.contains_key(name)
    }

    /// Drop a registry entry without touching the task it names.
    ///
    /// For a task that has already finished on its own — it stays out of the
    /// abort path and shutdown stops waiting on a name that is already done.
    /// Nothing is aborted, so this cannot cut a task short.
    pub async fn forget(&self, name: &str) {
        self.tasks.write().await.remove(name);
    }

    /// Abort and remove all tasks whose names start with `prefix`.
    pub async fn abort_matching(&self, prefix: &str) {
        let mut tasks = self.tasks.write().await;
        let keys: Vec<String> = tasks
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        for k in keys {
            if let Some(task) = tasks.remove(&k) {
                task.abort();
            }
        }
    }

    /// Abort and remove all tasks.
    pub async fn abort_all(&self) {
        let mut tasks = self.tasks.write().await;
        for (_, task) in tasks.drain() {
            task.abort();
        }
    }

    /// Remove and return a [`JoinHandle`] task by name, aborting it if present
    /// but stored as an [`AbortHandle`].
    ///
    /// Returns `None` if the name is missing or stored as an [`AbortHandle`].
    pub async fn remove_join_or_abort(&self, name: &str) -> Option<JoinHandle<()>> {
        match self.tasks.write().await.remove(name) {
            Some(Task::Join(handle)) => Some(handle),
            Some(task @ Task::Abort(_)) => {
                // Abort-handle tasks cannot be owned; abort and discard.
                task.abort();
                None
            }
            None => None,
        }
    }

    /// Returns the [`AbortHandle`] for a registered task without removing it.
    pub async fn get_abort_handle(&self, name: &str) -> Option<AbortHandle> {
        match self.tasks.read().await.get(name) {
            Some(Task::Join(handle)) => Some(handle.abort_handle()),
            Some(Task::Abort(handle)) => Some(handle.clone()),
            None => None,
        }
    }

    /// Remove and return all [`JoinHandle`] tasks whose names start with
    /// `prefix`, aborting any [`AbortHandle`] entries encountered.
    pub async fn remove_matching_join_or_abort(&self, prefix: &str) -> Vec<JoinHandle<()>> {
        let mut tasks = self.tasks.write().await;
        let keys: Vec<String> = tasks
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|k| match tasks.remove(&k) {
                Some(Task::Join(handle)) => Some(handle),
                Some(task) => {
                    task.abort();
                    None
                }
                None => None,
            })
            .collect()
    }

    /// Remove and return all remaining tasks.
    pub async fn take_all(&self) -> Vec<(String, Task)> {
        let mut tasks = self.tasks.write().await;
        std::mem::take(&mut *tasks).into_iter().collect()
    }
}
