/// 未接线的异步 hook 注册表：保持手动轮询与取消语义，不自行驱动运行时。
/// future 的错误由 HookResult 表达；这里只记录完成状态，不跨 await 持锁。
use super::types::{HookEvent, HookResult};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

pub struct AsyncHookTask {
    pub id: String,
    pub event: HookEvent,
    pub started_at: i64,
    pub future: BoxFuture<HookResult>,
    pub completed: Option<HookResult>,
}

pub struct AsyncHookRegistry {
    pending: HashMap<String, AsyncHookTask>,
}

impl AsyncHookRegistry {
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }

    pub fn register(&mut self, event: HookEvent, future: BoxFuture<HookResult>) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let task = AsyncHookTask {
            id: id.clone(),
            event,
            started_at: chrono::Utc::now().timestamp(),
            future,
            completed: None,
        };
        self.pending.insert(id.clone(), task);
        id
    }

    pub fn poll(&mut self, id: &str) -> Option<HookResult> {
        let task = self.pending.get_mut(id)?;

        if let Some(result) = task.completed.take() {
            self.pending.remove(id);
            return Some(result);
        }

        let mut cx = Context::from_waker(std::task::Waker::noop());
        match task.future.as_mut().poll(&mut cx) {
            Poll::Ready(result) => {
                self.pending.remove(id);
                Some(result)
            }
            Poll::Pending => None,
        }
    }

    pub fn cancel(&mut self, id: &str) {
        self.pending.remove(id);
    }

    pub fn cancel_all(&mut self) {
        self.pending.clear();
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_ids(&self) -> Vec<String> {
        self.pending.keys().cloned().collect()
    }

    pub fn is_pending(&self, id: &str) -> bool {
        self.pending.contains_key(id)
    }
}

impl Default for AsyncHookRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hooks::types::EnhancedHookDecision;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn completed_hook_is_returned_once_and_removed() {
        let mut registry = AsyncHookRegistry::new();
        let id = registry.register(HookEvent::Stop, Box::pin(async { HookResult::allow() }));

        let result = registry.poll(&id).expect("completed hook");

        assert!(matches!(result.decision, EnhancedHookDecision::Allow));
        assert_eq!(registry.pending_count(), 0);
        assert!(registry.poll(&id).is_none());
    }

    #[test]
    fn pending_hook_can_be_polled_again_after_becoming_ready() {
        let ready = Arc::new(AtomicBool::new(false));
        let future_ready = Arc::clone(&ready);
        let future = std::future::poll_fn(move |cx| {
            if future_ready.load(Ordering::SeqCst) {
                Poll::Ready(HookResult::allow())
            } else {
                // 保持手动轮询语义，同时覆盖 future 克隆和唤醒 waker 的行为。
                cx.waker().clone().wake();
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        });
        let mut registry = AsyncHookRegistry::new();
        let id = registry.register(HookEvent::Stop, Box::pin(future));

        assert!(registry.poll(&id).is_none());
        assert!(registry.is_pending(&id));
        ready.store(true, Ordering::SeqCst);
        assert!(registry.poll(&id).is_some());
        assert!(!registry.is_pending(&id));
    }

    #[test]
    fn cancelled_hooks_are_removed_without_polling() {
        let mut registry = AsyncHookRegistry::new();
        let first = registry.register(HookEvent::Stop, Box::pin(std::future::pending()));
        let second = registry.register(HookEvent::Stop, Box::pin(std::future::pending()));

        registry.cancel(&first);
        assert!(registry.poll(&first).is_none());
        assert_eq!(registry.pending_ids(), vec![second]);
        registry.cancel_all();
        assert_eq!(registry.pending_count(), 0);
    }
}
