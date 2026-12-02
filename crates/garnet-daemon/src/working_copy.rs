//! The daemon's record of what the mount corresponds to, and its lock.

use std::collections::HashSet;
use std::sync::Mutex;

use garnet_api::ApiError;
use garnet_api::ApiResult;
use jj_lib::op_store::OperationId;
use tokio::sync::Notify;

struct State {
    workspace_name: String,
    operation_id: OperationId,
    /// The session that holds the lock.
    locked_by: Option<u64>,
    /// Connections that have taken the lock and are still open: commands
    /// that may be between their snapshot and their checkout.
    commands: HashSet<u64>,
}

/// Sessions from here up are the daemon's own, not connections.
const FIRST_INTERNAL_SESSION: u64 = u64::MAX - 15;

/// Working-copy state shared by every connection.
///
/// The lock belongs to a session (a connection). jj takes it around each
/// command's snapshot and checkout, so two commands running in one mount
/// take turns, as they do with jj's on-disk working copy.
///
/// A command releases the lock between its snapshot and its checkout, and
/// expects the working copy not to move in between. Other commands moving
/// it is jj's ordinary concurrency; the daemon's own snapshots must not, so
/// they wait until every connection that has taken the lock is closed.
pub struct WorkingCopy {
    state: Mutex<State>,
    unlocked: Notify,
}

impl WorkingCopy {
    pub async fn guard(&self, session: u64) -> WorkingCopyGuard<'_> {
        self.lock(session).await;
        WorkingCopyGuard {
            copy: self,
            session,
        }
    }
    pub fn new(workspace_name: String, operation_id: OperationId) -> Self {
        Self {
            state: Mutex::new(State {
                workspace_name,
                operation_id,
                locked_by: None,
                commands: HashSet::new(),
            }),
            unlocked: Notify::new(),
        }
    }

    /// The workspace name and the operation the mount corresponds to.
    pub fn current(&self) -> (String, OperationId) {
        let state = self.state.lock().unwrap();
        (state.workspace_name.clone(), state.operation_id.clone())
    }

    /// Waits until `session` holds the lock.
    pub async fn lock(&self, session: u64) {
        loop {
            // Register for the wake-up before checking, so that an unlock
            // between the check and the wait is not missed.
            let unlocked = self.unlocked.notified();
            {
                let mut state = self.state.lock().unwrap();
                if state.locked_by.is_none() || state.locked_by == Some(session) {
                    state.locked_by = Some(session);
                    if session < FIRST_INTERNAL_SESSION {
                        state.commands.insert(session);
                    }
                    return;
                }
            }
            unlocked.await;
        }
    }

    /// Takes the lock for one of the daemon's own sessions once no command
    /// is under way.
    pub async fn guard_when_idle(&self, session: u64) -> WorkingCopyGuard<'_> {
        loop {
            let unlocked = self.unlocked.notified();
            {
                let mut state = self.state.lock().unwrap();
                if state.locked_by.is_none() && state.commands.is_empty() {
                    state.locked_by = Some(session);
                    return WorkingCopyGuard {
                        copy: self,
                        session,
                    };
                }
            }
            unlocked.await;
        }
    }

    /// Called when a connection closes: releases its lock and stops
    /// counting it as a command under way.
    pub fn disconnected(&self, session: u64) {
        let mut state = self.state.lock().unwrap();
        if state.locked_by == Some(session) {
            state.locked_by = None;
        }
        state.commands.remove(&session);
        self.unlocked.notify_waiters();
    }

    /// Releases the lock if `session` holds it.
    pub fn unlock(&self, session: u64) {
        let mut state = self.state.lock().unwrap();
        if state.locked_by == Some(session) {
            state.locked_by = None;
            self.unlocked.notify_waiters();
        }
    }

    /// Fails unless `session` holds the lock.
    pub fn require_lock(&self, session: u64) -> ApiResult<()> {
        if self.state.lock().unwrap().locked_by == Some(session) {
            Ok(())
        } else {
            Err(ApiError::LockNotHeld)
        }
    }

    pub fn set_workspace_name(&self, name: String) {
        self.state.lock().unwrap().workspace_name = name;
    }

    pub fn set_operation_id(&self, operation_id: OperationId) {
        self.state.lock().unwrap().operation_id = operation_id;
    }
}

pub struct WorkingCopyGuard<'a> {
    copy: &'a WorkingCopy,
    session: u64,
}

impl Drop for WorkingCopyGuard<'_> {
    fn drop(&mut self) {
        self.copy.unlock(self.session);
    }
}
