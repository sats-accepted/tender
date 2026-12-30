//! Spec 01, Processes: the write tasks that outlive a dropped call, which a stop waits for.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Longest a stop waits for those tasks once the node has stopped.
pub(crate) const DETACHED_STOP_WAIT: Duration = Duration::from_secs(10);

/// Counts the write tasks still running.
#[derive(Clone, Default)]
pub(crate) struct DetachedTasks(Arc<(AtomicUsize, Notify)>);

/// One running task, counted until dropped.
struct DetachedGuard(DetachedTasks);

impl DetachedTasks {
    fn guard(&self) -> DetachedGuard {
        self.0.0.fetch_add(1, Ordering::AcqRel);
        DetachedGuard(self.clone())
    }

    /// Spawns `task` on `runtime`, counted from before the spawn until it ends or is dropped.
    pub(crate) fn spawn_tracked<F>(&self, runtime: &Handle, task: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let guard = self.guard();
        runtime.spawn(async move {
            let _guard = guard;
            task.await
        })
    }

    async fn wait_idle(&self) {
        loop {
            // Created before the count is read: tokio's `Notify::notify_waiters` wakes only the
            // `Notified` futures that already exist.
            let idle = self.0.1.notified();
            if self.0.0.load(Ordering::Acquire) == 0 {
                return;
            }
            idle.await;
        }
    }

    /// Waits at most `limit` for no task to be running; else how many still are.
    pub(crate) async fn wait_idle_within(&self, limit: Duration) -> Result<(), usize> {
        if tokio::time::timeout(limit, self.wait_idle()).await.is_ok() {
            return Ok(());
        }
        match self.0.0.load(Ordering::Acquire) {
            0 => Ok(()),
            remaining => Err(remaining),
        }
    }
}

impl Drop for DetachedGuard {
    fn drop(&mut self) {
        let (running, idle) = &*self.0.0;
        if running.fetch_sub(1, Ordering::AcqRel) == 1 {
            idle.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::{Context, Waker};

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn waiting_for_idle_lasts_until_the_last_guard_drops() {
        let tasks = DetachedTasks::default();
        let (first, second) = (tasks.guard(), tasks.guard());
        let mut waiting = pin!(tasks.wait_idle());
        let mut context = Context::from_waker(Waker::noop());
        assert!(waiting.as_mut().poll(&mut context).is_pending());
        drop(first);
        assert!(waiting.as_mut().poll(&mut context).is_pending());
        drop(second);
        assert!(waiting.as_mut().poll(&mut context).is_ready());
    }

    #[test]
    fn a_tracked_task_is_counted_before_it_first_runs() {
        runtime().block_on(async {
            let tasks = DetachedTasks::default();
            let task = tasks.spawn_tracked(&Handle::current(), async {});
            // Polled by hand, so the task cannot run first.
            let mut context = Context::from_waker(Waker::noop());
            assert!(pin!(tasks.wait_idle()).poll(&mut context).is_pending());
            task.await.unwrap();
            assert!(pin!(tasks.wait_idle()).poll(&mut context).is_ready());
        });
    }

    #[test]
    fn a_wait_that_runs_out_says_how_many_tasks_are_left() {
        runtime().block_on(async {
            let tasks = DetachedTasks::default();
            let _held = (tasks.guard(), tasks.guard());
            drop(tasks.guard());
            assert_eq!(
                tasks.wait_idle_within(Duration::from_millis(10)).await,
                Err(2)
            );
        });
    }

    #[test]
    fn an_aborted_tracked_task_drops_its_guard_and_wakes_wait_idle_within() {
        runtime().block_on(async {
            let tasks = DetachedTasks::default();
            let task = tasks.spawn_tracked(&Handle::current(), std::future::pending::<()>());
            task.abort();
            let _ = task.await;
            assert_eq!(
                tasks.wait_idle_within(Duration::from_millis(50)).await,
                Ok(())
            );
        });
    }
}
