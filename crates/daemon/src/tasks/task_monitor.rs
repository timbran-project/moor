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

//! Task completion monitoring and lifecycle management

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::rpc::DeferredCalls;
use flume::Sender;
use moor_common::tasks::{TaskEnding, TaskId};
use moor_kernel::tasks::TaskHandle;

/// Waits for the results of tasks that captured calls are waiting on. A connection hears of its
/// own tasks through its session.
pub struct TaskMonitor {
    task_handles: papaya::HashMap<TaskId, (Arc<DeferredCalls>, TaskHandle)>,
    wake_signal: (Sender<()>, flume::Receiver<()>),
}

impl TaskMonitor {
    pub fn new() -> Arc<Self> {
        let wake_signal = flume::unbounded();
        let monitor = Self {
            task_handles: papaya::HashMap::new(),
            wake_signal,
        };

        Arc::new(monitor)
    }

    /// Monitor a task on behalf of a captured call, which was added to `deferred` first.
    pub(crate) fn add_deferred_task(
        &self,
        task_id: TaskId,
        task_handle: TaskHandle,
        deferred: Arc<DeferredCalls>,
    ) -> Result<(), String> {
        // Insert the task handle into the map
        let guard = self.task_handles.guard();
        if self
            .task_handles
            .insert(task_id, (deferred, task_handle), &guard)
            .is_some()
        {
            Err(format!("Task ID {task_id} already exists"))
        } else {
            // Signal the waiting thread that a new task was added
            let _ = self.wake_signal.0.try_send(());
            Ok(())
        }
    }

    /// Block indefinitely waiting for task completions until kill switch is activated
    pub fn wait_for_completions(&self, kill_switch: Arc<AtomicBool>) {
        loop {
            if kill_switch.load(Ordering::Relaxed) {
                return;
            }

            // Collect all the receives into one select
            let task_count = self.task_handles.len();
            let mut receives = Vec::with_capacity(task_count);
            let mut task_owners = Vec::with_capacity(task_count);

            {
                let guard = self.task_handles.guard();
                for (task_id, (deferred, task_handle)) in self.task_handles.iter(&guard) {
                    receives.push(task_handle.receiver().clone());
                    task_owners.push((*task_id, deferred.clone()));
                }
            }

            // Wait on the new-task signal as well as every task, so a task added now is noticed
            // without waiting for another task to finish or for the timeout.
            let selector = flume::Selector::new().recv(&self.wake_signal.1, |_| None);

            // Add all task receivers to the selector with their index as the mapped value
            let selector = receives
                .iter()
                .enumerate()
                .fold(selector, |sel, (index, recv)| {
                    sel.recv(recv, move |result| Some((index, result)))
                });

            match selector.wait_timeout(Duration::from_millis(1000)) {
                Ok(Some((index, result))) => {
                    self.process_task_completion(index, result, &task_owners);
                }
                Ok(None) => {
                    // New tasks were added. One rebuild covers them all.
                    while self.wake_signal.1.try_recv().is_ok() {}
                }
                Err(_) => {
                    // Timeout, check kill switch and continue
                }
            }
        }
    }

    fn process_task_completion(
        &self,
        index: usize,
        result: Result<moor_kernel::tasks::TaskResult, flume::RecvError>,
        task_owners: &[(TaskId, Arc<DeferredCalls>)],
    ) {
        let (task_id, deferred) = &task_owners[index];
        let guard = self.task_handles.guard();
        let Ok((task_id, outcome)) = result else {
            deferred.result_channel_closed(*task_id);
            self.task_handles.remove(task_id, &guard);
            return;
        };
        // A suspended task is still running, so its handle stays until it ends.
        let ended = outcome.ending != TaskEnding::Suspended;
        deferred.task_result(task_id, outcome);
        if ended {
            self.task_handles.remove(&task_id, &guard);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moor_common::tasks::TaskOutcome;
    use moor_var::v_int;
    use std::time::Instant;

    #[test]
    fn a_new_task_is_noticed_while_other_tasks_are_waiting() {
        let monitor = TaskMonitor::new();
        let deferred = DeferredCalls::new(1, 1, 1);
        let kill_switch = Arc::new(AtomicBool::new(false));

        let (_waiting_send, waiting_receive) = flume::unbounded();
        monitor
            .add_deferred_task(
                1,
                TaskHandle::new_mock(1, waiting_receive),
                deferred.clone(),
            )
            .unwrap();

        let thread = std::thread::spawn({
            let monitor = monitor.clone();
            let kill_switch = kill_switch.clone();
            move || monitor.wait_for_completions(kill_switch)
        });
        // Let the monitor settle into waiting on the first task alone.
        std::thread::sleep(Duration::from_millis(100));

        let (finished_send, finished_receive) = flume::unbounded();
        finished_send
            .send((2, TaskOutcome::completed(v_int(1))))
            .unwrap();
        let added = Instant::now();
        monitor
            .add_deferred_task(2, TaskHandle::new_mock(2, finished_receive), deferred)
            .unwrap();

        // The monitor drops a task's handle once it has passed the result on.
        while monitor.task_handles.pin().contains_key(&2) && added.elapsed().as_secs() < 5 {
            std::thread::yield_now();
        }
        let elapsed = added.elapsed();
        kill_switch.store(true, Ordering::Relaxed);
        monitor.wake_signal.0.send(()).unwrap();
        thread.join().unwrap();

        assert!(
            elapsed < Duration::from_millis(500),
            "new task's result took {elapsed:?} to be noticed"
        );
    }
}
