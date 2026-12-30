use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Background tasks that can be stopped, and waited for until they have. Clones share the group.
///
/// Once stopped, a group stays stopped: a task added later ends without running.
#[derive(Clone, Debug, Default)]
pub struct TaskGroup {
    tracker: TaskTracker,
    stopping: CancellationToken,
}

impl TaskGroup {
    /// Runs `task` until it ends or the group is stopped, which drops it wherever it is waiting. The
    /// result is `None` if it was stopped.
    pub fn spawn<T: Send + 'static>(&self, task: impl Future<Output = T> + Send + 'static) -> JoinHandle<Option<T>> {
        let stopping = self.stopping.clone();
        self.tracker.spawn(async move {
            tokio::select! {
                // checked first, so that a task doesn't carry on because another one was stopped
                biased;
                _ = stopping.cancelled() => None,
                result = task => Some(result),
            }
        })
    }

    /// Runs `task` until it ends, even if the group is stopped. It must end soon after
    /// [`Self::stopping`] does.
    pub fn spawn_to_end(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.tracker.spawn(task);
    }

    /// Completes once the group is told to stop.
    pub async fn stopping(&self) {
        self.stopping.cancelled().await
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.is_cancelled()
    }

    /// Tells the tasks to stop, without waiting for them. Call [`Self::stop`] to do so.
    pub fn start_stopping(&self) {
        self.stopping.cancel();
    }

    /// Stops the tasks, and waits until they have all ended.
    pub async fn stop(&self) {
        self.start_stopping();
        self.tracker.close();
        self.tracker.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn test_stop_drops_tasks_and_waits_for_those_that_run_to_the_end() {
        let tasks = TaskGroup::default();
        let endless = tasks.spawn(std::future::pending::<()>());
        let has_ended = Arc::new(AtomicBool::new(false));
        tasks.spawn_to_end({
            let (tasks, has_ended) = (tasks.clone(), has_ended.clone());
            async move {
                tasks.stopping().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                has_ended.store(true, Ordering::SeqCst);
            }
        });
        tasks.stop().await;
        assert!(has_ended.load(Ordering::SeqCst));
        assert_eq!(endless.await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_task_added_after_stop_does_not_run() {
        let tasks = TaskGroup::default();
        tasks.stop().await;
        assert_eq!(tasks.spawn(async { 1 }).await.unwrap(), None);
        tasks.stop().await;
    }

    #[tokio::test]
    async fn test_task_that_ends_by_itself_gives_its_result() {
        assert_eq!(TaskGroup::default().spawn(async { 1 }).await.unwrap(), Some(1));
    }
}
