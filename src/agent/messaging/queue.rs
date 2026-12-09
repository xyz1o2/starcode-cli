use parking_lot::Mutex;
use std::collections::VecDeque;

/// 可由调用方映射为本地化文案；不携带消息正文或图片数据。
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "Message queue capacity exceeded: {queued_items}/{max_items} items, {queued_bytes}/{max_bytes} bytes queued; incoming payload is {incoming_bytes} bytes"
)]
pub struct QueueCapacityError {
    pub queued_items: usize,
    pub max_items: usize,
    pub queued_bytes: usize,
    pub max_bytes: usize,
    pub incoming_bytes: usize,
}

struct QueueBounds<T> {
    max_items: usize,
    max_bytes: usize,
    weight: fn(&T) -> usize,
}

struct QueueState<T> {
    // 保存入队时的权重，消费/撤回均精确归还同一份额度。
    items: VecDeque<(T, usize)>,
    queued_bytes: usize,
}

/// 使用短临界区维护 FIFO；容量检查、入队、取走与撤回共用同一把锁。
pub struct AsyncMessageQueue<T> {
    state: Mutex<QueueState<T>>,
    bounds: Option<QueueBounds<T>>,
}

impl<T: Send + 'static> AsyncMessageQueue<T> {
    /// 默认保持无界，父代理队列行为不变。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                items: VecDeque::new(),
                queued_bytes: 0,
            }),
            bounds: None,
        }
    }

    pub fn with_bounds(max_items: usize, max_bytes: usize, weight: fn(&T) -> usize) -> Self {
        Self {
            bounds: Some(QueueBounds {
                max_items,
                max_bytes,
                weight,
            }),
            ..Self::new()
        }
    }

    /// 放到队尾；保留 String 错误接口以兼容现有消息生产者。
    pub fn enqueue(&self, item: T) -> Result<(), String> {
        self.try_enqueue(item).map_err(|error| error.to_string())
    }

    /// 满额直接拒绝新消息，绝不淘汰已经接收的消息。
    pub fn try_enqueue(&self, item: T) -> Result<(), QueueCapacityError> {
        let mut state = self.state.lock();
        let bytes = if let Some(bounds) = &self.bounds {
            let bytes = (bounds.weight)(&item);
            if state.items.len() >= bounds.max_items
                || bytes > bounds.max_bytes.saturating_sub(state.queued_bytes)
            {
                return Err(QueueCapacityError {
                    queued_items: state.items.len(),
                    max_items: bounds.max_items,
                    queued_bytes: state.queued_bytes,
                    max_bytes: bounds.max_bytes,
                    incoming_bytes: bytes,
                });
            }
            bytes
        } else {
            0
        };
        state.items.push_back((item, bytes));
        state.queued_bytes = state.queued_bytes.saturating_add(bytes);
        Ok(())
    }

    /// 检查待处理输入而不消费，供等待层决定是否返回 turn 边界。
    pub fn is_empty(&self) -> bool {
        self.state.lock().items.is_empty()
    }

    /// 取走队首消息并释放额度；与撤回共用短临界区，保证只有一个胜者。
    pub fn try_next(&self) -> Option<T> {
        let mut state = self.state.lock();
        let (item, bytes) = state.items.pop_front()?;
        state.queued_bytes -= bytes;
        Some(item)
    }

    /// 仅移除尚未被消费的消息并释放额度，余下消息保持原有顺序。
    pub fn remove_first(&self, predicate: impl Fn(&T) -> bool) -> Option<T> {
        let mut state = self.state.lock();
        let pos = state.items.iter().position(|(item, _)| predicate(item))?;
        let (item, bytes) = state.items.remove(pos)?;
        state.queued_bytes -= bytes;
        Some(item)
    }
}

impl<T: Send + 'static> Default for AsyncMessageQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_queue_accepts_exact_limits_and_preserves_accepted_messages() {
        let queue = AsyncMessageQueue::with_bounds(2, 5, String::len);
        queue.try_enqueue("abc".to_owned()).unwrap();
        queue.try_enqueue("de".to_owned()).unwrap();
        assert_eq!(
            queue.try_enqueue("f".to_owned()),
            Err(QueueCapacityError {
                queued_items: 2,
                max_items: 2,
                queued_bytes: 5,
                max_bytes: 5,
                incoming_bytes: 1,
            })
        );
        assert_eq!(queue.try_next().as_deref(), Some("abc"));
        assert_eq!(queue.try_next().as_deref(), Some("de"));
        assert!(queue.is_empty());
        assert_eq!(queue.state.lock().queued_bytes, 0);
    }

    #[test]
    fn bounded_queue_rejects_oversized_and_zero_capacity_inputs() {
        let queue = AsyncMessageQueue::with_bounds(2, 3, String::len);
        assert!(queue.try_enqueue("four".to_owned()).is_err());
        assert!(queue.is_empty());
        queue.try_enqueue("abc".to_owned()).unwrap();
        assert!(queue.try_enqueue("d".to_owned()).is_err());
        assert_eq!(queue.try_next().as_deref(), Some("abc"));
        assert!(AsyncMessageQueue::with_bounds(0, 10, String::len)
            .try_enqueue(String::new())
            .is_err());
        assert!(AsyncMessageQueue::with_bounds(1, 0, String::len)
            .try_enqueue("a".to_owned())
            .is_err());
    }

    #[test]
    fn bounded_queue_consumption_and_withdrawal_release_both_limits() {
        let queue = AsyncMessageQueue::with_bounds(2, 5, String::len);
        queue.try_enqueue("abc".to_owned()).unwrap();
        queue.try_enqueue("de".to_owned()).unwrap();
        assert_eq!(queue.try_next().as_deref(), Some("abc"));
        queue.try_enqueue("fgh".to_owned()).unwrap();
        assert_eq!(queue.remove_first(|s| s == "de").as_deref(), Some("de"));
        queue.try_enqueue("ij".to_owned()).unwrap();
        assert_eq!(queue.try_next().as_deref(), Some("fgh"));
        assert_eq!(queue.try_next().as_deref(), Some("ij"));
        assert!(queue.is_empty());
        assert_eq!(queue.state.lock().queued_bytes, 0);
    }

    #[test]
    fn byte_limit_cannot_wrap_at_usize_max() {
        let queue = AsyncMessageQueue::with_bounds(3, usize::MAX, |bytes: &usize| *bytes);
        queue.try_enqueue(usize::MAX - 1).unwrap();
        assert!(queue.try_enqueue(2).is_err());
        queue.try_enqueue(1).unwrap();
        assert_eq!(queue.state.lock().queued_bytes, usize::MAX);
        assert!(queue.try_enqueue(1).is_err());
        assert_eq!(queue.try_next(), Some(usize::MAX - 1));
        assert_eq!(queue.try_next(), Some(1));
        assert_eq!(queue.state.lock().queued_bytes, 0);
        queue.try_enqueue(usize::MAX).unwrap();
        assert_eq!(queue.remove_first(|_| true), Some(usize::MAX));
        assert_eq!(queue.state.lock().queued_bytes, 0);
    }

    #[test]
    fn concurrent_enqueue_enforces_count_and_byte_limits_atomically() {
        // 分别让条数和字节数成为瓶颈；竞争失败不能覆盖已接收的数据。
        for (max_items, max_bytes) in [(4, 100), (100, 8)] {
            let queue = std::sync::Arc::new(AsyncMessageQueue::with_bounds(
                max_items,
                max_bytes,
                |_: &usize| 2,
            ));
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
            let senders: Vec<_> = (0..16)
                .map(|id| {
                    let queue = queue.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        queue.try_enqueue(id).ok().map(|()| id)
                    })
                })
                .collect();
            let mut accepted: Vec<_> = senders
                .into_iter()
                .filter_map(|sender| sender.join().unwrap())
                .collect();
            assert_eq!(accepted.len(), 4);
            assert_eq!(queue.state.lock().queued_bytes, 8);
            let mut consumed = Vec::new();
            while let Some(id) = queue.try_next() {
                consumed.push(id);
            }
            accepted.sort_unstable();
            consumed.sort_unstable();
            assert_eq!(consumed, accepted);
            assert_eq!(queue.state.lock().queued_bytes, 0);
            queue.try_enqueue(16).unwrap();
        }
    }

    #[test]
    fn default_queue_keeps_unbounded_fifo_behavior() {
        let queue = AsyncMessageQueue::new();
        for id in 0..128 {
            queue.enqueue(id).unwrap();
        }
        for id in 0..128 {
            assert_eq!(queue.try_next(), Some(id));
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn withdrawal_preserves_fifo_and_cannot_remove_consumed_messages() {
        let queue = AsyncMessageQueue::new();
        for id in 1..=3 {
            queue.enqueue(id).unwrap();
        }
        assert_eq!(queue.remove_first(|id| *id == 2), Some(2));
        assert_eq!(queue.try_next(), Some(1));
        assert_eq!(queue.remove_first(|id| *id == 1), None);
        assert_eq!(queue.try_next(), Some(3));
        assert_eq!(queue.try_next(), None);
    }

    #[test]
    fn consumption_and_withdrawal_have_exactly_one_winner() {
        let queue = std::sync::Arc::new(AsyncMessageQueue::new());
        queue.enqueue(7).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let consumer_queue = queue.clone();
        let consumer_barrier = barrier.clone();
        let consumer = std::thread::spawn(move || {
            consumer_barrier.wait();
            consumer_queue.try_next()
        });
        barrier.wait();
        let withdrawn = queue.remove_first(|id| *id == 7);
        let consumed = consumer.join().unwrap();
        assert_ne!(withdrawn.is_some(), consumed.is_some());
        assert_eq!(withdrawn.or(consumed), Some(7));
        assert_eq!(queue.try_next(), None);
    }
}
