// Copyright (C) 2026 Ryan Daum <ryan.daum@gmail.com> This program is free
// software: you can redistribute it and/or modify it under the terms of the GNU
// Affero General Public License as published by the Free Software Foundation,
// version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT
// ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
// FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more
// details.
//
// You should have received a copy of the GNU Affero General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

//! Task membership, permission queries, and mailbox storage under the lifecycle lock.
//!
//! `register_task` owns live membership; `insert_active` installs worker metadata. `dispatch` and
//! `running_dispatch` borrow the current worker identity. Suspension records and wake indexes live
//! in `suspension`. `completion` delivers results and releases membership; `cancellation` applies
//! cancellation arbitration. These methods borrow state and never acquire the lifecycle mutex.
//! Scheduler modules own transaction, session, admission, and dispatch policy.

use crate::{tasks::task_pool::TaskThreadPool, vm::extract_anonymous_refs_from_vm_exec_state};
use ahash::AHasher;
use fast_telemetry::{ExportMetrics, Gauge, LabelEnum, LabeledGauge, MetricVisitor};
use moor_common::{
    model::TaskPermissions,
    tasks::{Session, TaskEnding, TaskId, TaskOutcome},
    util::Timestamp,
};
use moor_var::{E_INVARG, E_PERM, ErrorCode, Obj, Var};
use std::{
    collections::{HashMap, VecDeque},
    hash::BuildHasherDefault,
    sync::{Arc, LazyLock},
};
use tracing::error;
use uuid::Uuid;

mod active;
mod cancellation;
mod completion;
mod persistence;
mod suspension;
mod task_writer;

pub(crate) use active::{
    ActiveAuthority, LiveTaskRegistration, LiveTaskRegistry, RunningTask, RunningTaskPhase,
    TaskDispatch,
};
pub(crate) use suspension::RegisteredSuspendedTask;
pub use suspension::{SuspendedTask, SuspensionQ, WakeCondition, WakeConditionType};

#[derive(ExportMetrics)]
#[metric_prefix = "tasks"]
struct TaskPopulation {
    #[help = "Tasks occupying a task slot: running, or finishing a commit or suspension"]
    active: Gauge,
    #[help = "Suspended tasks, by what they are waiting for"]
    suspended: LabeledGauge<WakeConditionType>,
}

static TASK_POPULATION: LazyLock<TaskPopulation> = LazyLock::new(|| TaskPopulation {
    active: Gauge::new(),
    suspended: LabeledGauge::new(),
});

/// Visit the counts of active and suspended tasks, as of the last `record_population`.
pub fn visit_task_population<V: MetricVisitor + ?Sized>(visitor: &mut V) {
    TASK_POPULATION.visit_metrics(visitor);
}

/// Task membership and shared mailboxes under the lifecycle mutex.
pub struct TaskQ {
    /// Information about the active, running tasks. The actual `Task` is owned by the task thread
    /// and this is just an information, and control record for communicating with it.
    pub(crate) active: HashMap<TaskId, RunningTask, BuildHasherDefault<AHasher>>,
    /// Tasks in various types of suspension:
    ///     Forked background tasks that will execute someday
    ///     Suspended foreground tasks that are either indefinitely suspended or will execute someday
    ///     Suspended tasks waiting for input from the player or a task id to complete
    pub(crate) suspended: SuspensionQ,
    /// Thread pool for task execution
    pub(crate) thread_pool: TaskThreadPool,
    /// Inter-task message queues. Keyed by receiving task_id, shared across active and suspended.
    /// Each message stores enqueue timestamp for mailbox-wait latency accounting.
    pub(crate) task_message_queues:
        HashMap<TaskId, VecDeque<(Timestamp, Var)>, BuildHasherDefault<AHasher>>,
    /// Task membership shared with lock-free scheduler readers.
    pub(crate) live_tasks: LiveTaskRegistry,
    /// Terminal results delivered since the last drain, for the scheduler to
    /// settle native-schedule firings against. Every terminal path funnels
    /// through `send_task_result_direct`, so recording there catches them all.
    pub(crate) settled_results: Vec<(TaskId, TaskOutcome)>,
    /// Tasks whose stops a connection is told of. Keyed by task id, shared across active and
    /// suspended.
    pub(crate) reported_tasks: HashMap<TaskId, ReportedTask, BuildHasherDefault<AHasher>>,
}

/// A task whose stops are reported to a connection.
pub(crate) struct ReportedTask {
    session: Arc<dyn Session>,
    /// The connection started the task, and hears of every stop until the task ends. Otherwise
    /// it answered the task's `read()`, and hears of the next stop only.
    started: bool,
    /// The input request the task was last given an answer to, when it has not stopped since.
    answered_input: Option<Uuid>,
}

impl TaskQ {
    /// A connection started `task_id` with a command or a verb call.
    pub(crate) fn report_stops(&mut self, task_id: TaskId, session: Arc<dyn Session>) {
        self.reported_tasks.insert(
            task_id,
            ReportedTask {
                session,
                started: true,
                answered_input: None,
            },
        );
    }

    /// A connection answered the input request of `task_id`, which is about to run again.
    pub(crate) fn input_answered(
        &mut self,
        task_id: TaskId,
        session: Arc<dyn Session>,
        input_request_id: Uuid,
    ) {
        self.reported_tasks
            .entry(task_id)
            .or_insert(ReportedTask {
                session,
                started: false,
                answered_input: None,
            })
            .answered_input = Some(input_request_id);
    }

    /// The task ended, suspended, or asked for input. Tell the connection that is waiting to
    /// hear of it, if there is one.
    pub(crate) fn task_stopped(&mut self, task_id: TaskId, outcome: &TaskOutcome) {
        let Some(reported) = self.reported_tasks.get_mut(&task_id) else {
            return;
        };
        reported
            .session
            .task_stopped(task_id, outcome, reported.answered_input.take());
        if !reported.started || outcome.ending != TaskEnding::Suspended {
            self.reported_tasks.remove(&task_id);
        }
    }

    /// Count the active and suspended tasks for export. This walks the suspended tasks, so the
    /// timer loop calls it about once a second rather than every tick.
    pub(crate) fn record_population(&self) {
        TASK_POPULATION.active.set(self.active.len() as i64);
        let mut counts = [0i64; WakeConditionType::CARDINALITY];
        for task in self.suspended.tasks.values() {
            counts[task.wake_condition.condition_type().as_index()] += 1;
        }
        for (index, count) in counts.into_iter().enumerate() {
            TASK_POPULATION
                .suspended
                .set(WakeConditionType::from_index(index), count);
        }
    }

    pub fn new(suspended: SuspensionQ) -> Self {
        let live_tasks = suspended.live_tasks.clone();
        let thread_pool = TaskThreadPool::configured().expect("Failed to create task thread pool");

        Self {
            active: Default::default(),
            suspended,
            thread_pool,
            task_message_queues: HashMap::default(),
            live_tasks,
            settled_results: Vec::new(),
            reported_tasks: Default::default(),
        }
    }

    #[inline]
    pub(crate) fn insert_active(&mut self, task_id: TaskId, task: RunningTask) {
        assert_eq!(task_id, task.registration.task_id());
        self.active.insert(task_id, task);
    }

    #[inline]
    pub(crate) fn register_task(&self, task_id: TaskId) -> LiveTaskRegistration {
        self.live_tasks.register(task_id)
    }

    #[inline]
    fn authority_may_kill_task(
        &self,
        task_id: TaskId,
        sender_authority: TaskPermissions,
    ) -> Result<bool, ErrorCode> {
        if self.suspended.get(task_id).is_some() {
            if sender_authority.is_wizard()
                || self.suspended.authority_principal_controls_task(
                    task_id,
                    sender_authority.principal(),
                    true,
                )
            {
                return Ok(true);
            }
            return Err(E_PERM);
        }

        let Some(tc) = self.active.get(&task_id) else {
            return Err(E_INVARG);
        };

        if sender_authority.controls(&tc.authority_principal.load()) {
            return Ok(false);
        }

        Err(E_PERM)
    }

    #[inline]
    pub(in crate::tasks) fn require_resume_authority(
        &self,
        task_id: TaskId,
        sender_authority: TaskPermissions,
    ) -> Result<(), ErrorCode> {
        if self.suspended.authority_principal_controls_task(
            task_id,
            sender_authority.principal(),
            false,
        ) {
            return Ok(());
        }

        if !sender_authority.is_wizard() {
            return Err(E_PERM);
        }

        if self.suspended.get(task_id).is_none() {
            error!(task = task_id, "Task not found for resume request");
            return Err(E_INVARG);
        }

        Ok(())
    }

    #[inline]
    pub(crate) fn require_task_send_authority(
        &self,
        target_task_id: TaskId,
        sender_authority: TaskPermissions,
    ) -> Result<(), ErrorCode> {
        let Some(owner) = self.task_owner(target_task_id) else {
            return Err(E_INVARG);
        };

        if sender_authority.controls(&owner) {
            return Ok(());
        }

        Err(E_PERM)
    }

    pub(crate) fn dispatch(&self, task_id: TaskId) -> Option<TaskDispatch> {
        self.active
            .get(&task_id)
            .map(|task| TaskDispatch::new(task_id, task.control.clone()))
    }

    pub(crate) fn is_current_dispatch(&self, dispatch: &TaskDispatch) -> bool {
        self.active
            .get(&dispatch.task_id())
            .is_some_and(|task| dispatch.matches(task))
    }

    /// Check if a task exists and return its controlling principal.
    /// Checks both active and suspended tasks atomically.
    pub(crate) fn task_owner(&self, task_id: TaskId) -> Option<Obj> {
        // Check active tasks first
        if let Some(running) = self.active.get(&task_id) {
            return Some(running.authority_principal.load());
        }

        // Check suspended tasks
        self.suspended.task_owner(task_id)
    }

    /// Worker requests can change only their own dispatch while it is still executing.
    /// Callers retain the lifecycle lock from this check through the corresponding mutation.
    pub(crate) fn is_running_dispatch(&self, dispatch: &TaskDispatch) -> bool {
        self.running_dispatch(dispatch).is_some()
    }

    pub(crate) fn running_dispatch(&self, dispatch: &TaskDispatch) -> Option<&RunningTask> {
        self.active
            .get(&dispatch.task_id())
            .filter(|task| dispatch.matches(task) && task.phase == RunningTaskPhase::Running)
    }

    pub(crate) fn running_dispatch_mut(
        &mut self,
        dispatch: &TaskDispatch,
    ) -> Option<&mut RunningTask> {
        self.active
            .get_mut(&dispatch.task_id())
            .filter(|task| dispatch.matches(task) && task.phase == RunningTaskPhase::Running)
    }

    /// Collect anonymous object references from all suspended tasks
    pub(crate) fn collect_anonymous_object_references(&self) -> std::collections::HashSet<Obj> {
        let mut refs = std::collections::HashSet::new();

        // Scan all suspended tasks
        for suspended_task in self.suspended.records() {
            // Scan the current VM state
            let current_vm_state = suspended_task.task.vm_host.vm_exec_state();
            extract_anonymous_refs_from_vm_exec_state(current_vm_state, &mut refs);

            // Scan the retry state
            extract_anonymous_refs_from_vm_exec_state(&suspended_task.task.retry_state, &mut refs);
        }

        self.suspended.collect_resume_references(&mut refs);
        refs
    }

    /// Deliver a message to a task's incoming queue. If the target task is suspended
    /// waiting for messages (WakeCondition::TaskMessage), trigger an immediate wake.
    pub(crate) fn deliver_message(&mut self, target_task_id: TaskId, value: Var) {
        self.task_message_queues
            .entry(target_task_id)
            .or_default()
            .push_back((Timestamp::now(), value));

        // If the target is suspended and waiting for messages, wake it immediately
        if self
            .suspended
            .message_waiting_tasks
            .contains(&target_task_id)
        {
            self.suspended.enqueue_immediate_wake(target_task_id);
        }
    }

    /// Drain all messages from a task's queue, returning them.
    pub(crate) fn drain_messages(&mut self, task_id: TaskId) -> Vec<Var> {
        let (messages, _, _) = self.drain_messages_with_wait_nanos(task_id);
        messages
    }

    /// Drain all messages from a task's queue and include aggregate wait-time accounting.
    /// Returns `(messages, total_wait_nanos, message_count)`.
    pub(crate) fn drain_messages_with_wait_nanos(
        &mut self,
        task_id: TaskId,
    ) -> (Vec<Var>, u128, usize) {
        let now = Timestamp::now();
        self.task_message_queues
            .remove(&task_id)
            .map(|q| {
                let mut total_wait_nanos = 0u128;
                let mut messages = Vec::with_capacity(q.len());
                let message_count = q.len();
                for (enqueued_at, value) in q {
                    total_wait_nanos += now.duration_since(enqueued_at).as_nanos();
                    messages.push(value);
                }
                (messages, total_wait_nanos, message_count)
            })
            .unwrap_or((Vec::new(), 0, 0))
    }

    /// Return the current number of messages in a task's mailbox.
    pub(crate) fn mailbox_len(&self, task_id: TaskId) -> usize {
        self.task_message_queues
            .get(&task_id)
            .map_or(0, |q| q.len())
    }

    /// Remove a task's message queue (e.g., when task is killed/completed).
    pub(crate) fn remove_message_queue(&mut self, task_id: TaskId) {
        self.task_message_queues.remove(&task_id);
    }

    /// Trigger database compaction to reclaim space and reduce journal size.
    pub fn compact(&self) {
        self.suspended.compact();
    }
}

#[cfg(test)]
mod tests;
