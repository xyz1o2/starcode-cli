//! 编排运行的有效执行预算：只暂停实际确认等待，并按并发等待的区间并集计时。
//!
//! 状态由同步锁和 RAII guard 管理，等待 future 被丢弃也会恢复预算；不依赖广播事件。

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::{sync::Notify, time::Instant};

pub(crate) struct ConfirmationBudget {
    clock: Mutex<Clock>,
    changed: Notify,
}

struct Clock {
    pending: usize,
    active: Duration,
    resumed: Instant,
}

pub(crate) struct ConfirmationWaitGuard(Arc<ConfirmationBudget>);

impl Default for ConfirmationBudget {
    fn default() -> Self {
        Self {
            clock: Mutex::new(Clock {
                pending: 0,
                active: Duration::ZERO,
                resumed: Instant::now(),
            }),
            changed: Notify::new(),
        }
    }
}

impl ConfirmationBudget {
    pub(crate) fn waiting(self: &Arc<Self>) -> ConfirmationWaitGuard {
        let mut clock = self.clock.lock().expect("confirmation budget poisoned");
        if clock.pending == 0 {
            let elapsed = clock.resumed.elapsed();
            clock.active += elapsed;
        }
        clock.pending += 1;
        drop(clock);
        self.changed.notify_waiters();
        ConfirmationWaitGuard(self.clone())
    }

    /// 只有一个运行计时任务消费此通知；先注册再读状态，避免确认切换时丢失唤醒。
    pub(crate) async fn exhausted_after(&self, limit: Duration) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let remaining = {
                let clock = self.clock.lock().expect("confirmation budget poisoned");
                let elapsed = clock.active
                    + if clock.pending == 0 {
                        clock.resumed.elapsed()
                    } else {
                        Duration::ZERO
                    };
                if elapsed >= limit {
                    return;
                }
                (clock.pending == 0).then(|| limit - elapsed)
            };
            if let Some(remaining) = remaining {
                tokio::select! {
                    _ = &mut changed => {},
                    _ = tokio::time::sleep(remaining) => {},
                }
            } else {
                changed.await;
            }
        }
    }
}

impl Drop for ConfirmationWaitGuard {
    fn drop(&mut self) {
        let mut clock = self.0.clock.lock().expect("confirmation budget poisoned");
        clock.pending -= 1;
        if clock.pending == 0 {
            clock.resumed = Instant::now();
        }
        drop(clock);
        self.0.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overlapping_waits_pause_union_and_drop_resumes() {
        let budget = Arc::new(ConfirmationBudget::default());
        let first = budget.waiting();
        let second = budget.waiting();
        let timer = budget.exhausted_after(Duration::from_millis(60));
        tokio::pin!(timer);
        assert!(tokio::time::timeout(Duration::from_millis(80), &mut timer)
            .await
            .is_err());
        drop(first);
        assert!(tokio::time::timeout(Duration::from_millis(80), &mut timer)
            .await
            .is_err());
        drop(second);
        tokio::time::timeout(Duration::from_secs(1), timer)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn completed_wait_does_not_subtract_future_execution() {
        let budget = Arc::new(ConfirmationBudget::default());
        drop(budget.waiting());
        tokio::time::timeout(
            Duration::from_secs(1),
            budget.exhausted_after(Duration::from_millis(30)),
        )
        .await
        .unwrap();
    }
}
