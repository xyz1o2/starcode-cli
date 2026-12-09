// ── Search Engine Cache Manager ──────────────────────────────────────────────
//
// Replaces the global static Mutex caches that were in codebase_search.
// Uses parking_lot::RwLock (no poisoning) + true LRU eviction for bounded memory.
//
// Architecture decision: caches are owned by ContextEngine and passed to
// semantic search functions via Arc. When None (standalone/test), caching
// is skipped entirely and search engine is built fresh each call.

use super::search_engine::SearchEngine;
use lru::LruCache;
use parking_lot::RwLock;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

/// Cached search engine with validity signal (mtime of index.json).
#[derive(Clone)]
pub struct CachedSearchEngine {
    pub engine: SearchEngine,
    pub index_mtime: Option<SystemTime>,
}

/// Maximum number of cached search engines (one per project + budget profile).
///
/// 之前是 3，且淘汰是随机的：多项目/多 profile 切换时热点引擎会被无辜踢出，
/// 下一次检索只能全量重建。改成 LRU + 6 个槽位后热点常驻。
const MAX_CACHED_ENGINES: usize = 6;
/// Maximum number of cached query results.
const MAX_CACHED_QUERIES: usize = 256;

/// 引擎的轻量元信息（不克隆整个引擎），供状态展示与预算核算。
#[derive(Debug, Clone, Copy)]
pub struct EngineMeta {
    pub doc_count: usize,
    pub total_bytes: u64,
    pub index_mtime: Option<SystemTime>,
    /// 索引里是否存在任何 CJK token。
    ///
    /// 触发侧的语言闸门要靠它判断"中文关键词有没有可能命中这个代码库"：
    /// 索引里一个中文 token 都没有时，中文关键词是**数学上**零命中，
    /// 发过去只会白烧一轮。
    pub has_cjk_token: bool,
}

/// `patch_engine` 的结果。
///
/// `Missing` / `Stale` 都意味着"缓存里的引擎不可作为补丁基底"，
/// 调用方应回退全量重建。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchOutcome {
    /// 补丁已在写锁内应用（无论是否真的改动了引擎）。
    Applied,
    /// 该 key 没有缓存引擎。
    Missing,
    /// 缓存引擎的 mtime 与调用方持有的令牌不符 —— 有别的构建抢先落地。
    Stale,
}

/// Thread-safe cache manager for search engines and query results.
///
/// Uses parking_lot locks exclusively: they do not track poisoning, so a
/// panic in a lock-holding thread simply releases the lock. This is the
/// correct behaviour for caches where data can always be rebuilt.
pub struct SearchEngineCacheManager {
    /// Cached pre-built SearchEngines, keyed by (canonical_project_root, budget_profile_key).
    ///
    /// 必须是真正的 LRU：`get_engine` 命中会把条目提到队首，热点项目不会被
    /// 随机淘汰。原先的 HashMap + `iter().next()` 淘汰等同于随机丢弃。
    engine_cache: RwLock<LruCache<(PathBuf, String), CachedSearchEngine>>,
    /// LRU query result cache, keyed by (canonical_root, query, index_mtime).
    query_cache: RwLock<LruCache<(PathBuf, String, Option<SystemTime>), String>>,
    revision: AtomicU64,
}

/// 进程级共享的搜索引擎缓存。
///
/// 以前 `SearchEngineCacheManager` 在 `ContextEngine::new()` 里创建，
/// 而 `CodebaseSearchTool` 在 runtime_bootstrap 里**独立**创建自己的一份 ——
/// 两边不是同一个对象。于是：
/// - watcher 把建好的索引写进 **它那份** cache
/// - `CodebaseSearchTool` 去读 **自己那份**（永远是空的）
///
/// 结果是 `with_cache` 零调用者、`search_cache` 恒为 `None`，
/// `resolve_engine` 每次都走「无缓存 → 同步全量构建」——
/// 每次检索重建 851 个文件、10 MB，实测 11 秒；
/// 而 serve-stale-while-rebuild、增量索引、`is_engine_ready` 全部形同虚设。
///
/// 改成进程级单例后，watcher 与工具指向同一个 manager，
/// 索引只建一次，两边都能读到。
static SHARED_SEARCH_CACHE: std::sync::LazyLock<Arc<SearchEngineCacheManager>> =
    std::sync::LazyLock::new(|| Arc::new(SearchEngineCacheManager::new()));

/// 取进程级共享的搜索引擎缓存。
pub fn shared_search_cache() -> Arc<SearchEngineCacheManager> {
    SHARED_SEARCH_CACHE.clone()
}

/// 某个项目根下已缓存的引擎里是否存在 CJK token。
///
/// 返回 `None` = 该项目还没有缓存好的引擎（冷启动）—— 调用方应据此**放行**：
/// "不知道"不等于"不匹配"，据此拦截会把一次本该成功的检索也毙掉。
///
/// 只看**内容**不看 mtime：语言构成是代码库的属性，不是某个 revision 的属性。
/// 索引过期时用旧引擎的判断照样成立。
pub fn shared_root_has_cjk_token(root: &Path) -> Option<bool> {
    shared_search_cache().root_has_cjk_token(root)
}

/// 某个项目根下，这组检索词在索引里的**覆盖率**（0.0 = 一个都没出现过）。
///
/// 用途：自动触发的语言闸门。它此前只问"索引里有没有**任何**中文 token" ——
/// 项目里有一两处中文注释就放行，于是中文 query 照发，必然零命中。
/// 覆盖率问的是**这组词本身**在不在倒排表里，是能命中的必要条件。
///
/// 返回 `None` = 该项目还没有缓存好的引擎（冷启动）—— 调用方据此放行：
/// "不知道"不等于"不匹配"。
pub fn shared_root_term_coverage(root: &Path, terms: &[String]) -> Option<f64> {
    shared_search_cache().root_term_coverage(root, terms)
}

/// 某个项目根下最常见的标识符（词表锚点，给查询改写用）。
///
/// 返回 `None` = 该项目还没有缓存好的引擎（冷启动）—— 此时改写提示里
/// 没有词表锚点，退回"纯猜"，但仍能工作（只是命中率低）。
pub fn shared_root_identifier_vocabulary(root: &Path, limit: usize) -> Option<Vec<String>> {
    shared_search_cache().root_identifier_vocabulary(root, limit)
}

impl SearchEngineCacheManager {
    pub fn new() -> Self {
        Self {
            engine_cache: RwLock::new(LruCache::new(
                NonZeroUsize::new(MAX_CACHED_ENGINES).unwrap(),
            )),
            revision: AtomicU64::new(0),
            query_cache: RwLock::new(LruCache::new(
                NonZeroUsize::new(MAX_CACHED_QUERIES).unwrap(),
            )),
        }
    }

    /// Look up a cached search engine. Returns None if not found or mtime mismatch.
    pub fn get_engine(
        &self,
        key: &(PathBuf, String),
        current_mtime: Option<SystemTime>,
    ) -> Option<SearchEngine> {
        // LruCache::get 需要 &mut，命中即提到最近使用端。搜索结果重建成本很高，
        // 这里的写锁代价远小于一次全量索引。
        let mut cache = self.engine_cache.write();
        cache.get(key).and_then(|cached| {
            if cached.index_mtime == current_mtime && current_mtime.is_some() {
                Some(cached.engine.clone())
            } else {
                None
            }
        })
    }

    /// 取最近一次构建的引擎（无论 mtime 是否匹配），供 serve-stale-while-rebuild：
    /// 索引过期时先拿旧引擎立即回答，后台重建完成后自然切换。
    pub fn get_engine_stale(
        &self,
        key: &(PathBuf, String),
    ) -> Option<(SearchEngine, Option<SystemTime>)> {
        let cache = self.engine_cache.read();
        cache
            .peek(key)
            .map(|cached| (cached.engine.clone(), cached.index_mtime))
    }

    /// 引擎的元信息快照（不克隆引擎本体）。
    pub fn engine_meta(&self, key: &(PathBuf, String)) -> Option<EngineMeta> {
        let cache = self.engine_cache.read();
        cache.peek(key).map(|cached| EngineMeta {
            doc_count: cached.engine.doc_count(),
            total_bytes: cached.engine.total_bytes(),
            index_mtime: cached.index_mtime,
            has_cjk_token: cached.engine.has_cjk_token(),
        })
    }

    /// 某个项目根下已缓存的引擎里是否存在 CJK token。
    ///
    /// 返回 `None` = 该项目还没有缓存好的引擎（冷启动）—— 调用方应据此**放行**：
    /// "不知道"不等于"不匹配"，据此拦截会把一次本该成功的检索也毙掉。
    ///
    /// 只看**内容**不看 mtime：语言构成是代码库的属性，不是某个 revision 的属性。
    /// 索引过期时用旧引擎的判断照样成立。
    pub fn root_has_cjk_token(&self, root: &Path) -> Option<bool> {
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let cache = self.engine_cache.read();
        let mut seen = false;
        let mut has_cjk = false;
        for ((path, _), cached) in cache.iter() {
            if *path == canonical {
                seen = true;
                has_cjk |= cached.engine.has_cjk_token();
            }
        }
        seen.then_some(has_cjk)
    }

    /// 某组检索词在这个项目根的索引里的覆盖率（0.0~1.0）。
    ///
    /// 与 [`Self::root_has_cjk_token`] 同样的"冷启动返回 `None`"约定：
    /// 没有引擎就不知道覆盖率，此时不该据此拦下检索。
    pub fn root_term_coverage(&self, root: &Path, terms: &[String]) -> Option<f64> {
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let cache = self.engine_cache.read();
        let mut coverage: Option<f64> = None;
        for ((path, _), cached) in cache.iter() {
            if *path == canonical {
                // 只看内容不看 mtime：词在不在索引里是代码库的属性。
                let current = cached.engine.term_coverage(terms);
                coverage = Some(coverage.map_or(current, |prev| prev.max(current)));
            }
        }
        coverage
    }

    /// 这个项目根的标识符词表（给查询改写当锚点）。
    ///
    /// 与覆盖率同样的"冷启动返回 `None`"约定。
    pub fn root_identifier_vocabulary(&self, root: &Path, limit: usize) -> Option<Vec<String>> {
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let cache = self.engine_cache.read();
        let mut vocabulary: Option<Vec<String>> = None;
        for ((path, _), cached) in cache.iter() {
            if *path == canonical {
                let current = cached.engine.identifier_vocabulary(limit);
                vocabulary = Some(match vocabulary {
                    Some(mut prev) => {
                        for token in current {
                            if !prev.contains(&token) {
                                prev.push(token);
                            }
                        }
                        prev.truncate(limit);
                        prev
                    }
                    None => current,
                });
            }
        }
        vocabulary
    }

    /// 在写锁内对一个已缓存引擎施加增量补丁。
    ///
    /// `expected_mtime` 就是并发令牌：它在**写锁内**与缓存当前 mtime 比对，
    /// 因此 `Stale` 检测天然 race-free，不需要引入额外的锁。
    ///
    /// **`Applied` 时无条件把 mtime 盖成 `new_mtime`** —— 即使 `f` 返回 `false`
    /// （无实际改动，例如变更文件全是非索引类型）。否则 `get_engine` 永远不命中，
    /// 查询路径每轮都会触发一次刷新，形成死循环。这是本设计最隐蔽的正确性点。
    pub fn patch_engine<F>(
        &self,
        key: &(PathBuf, String),
        expected_mtime: Option<SystemTime>,
        new_mtime: Option<SystemTime>,
        f: F,
    ) -> PatchOutcome
    where
        F: FnOnce(&mut SearchEngine) -> bool,
    {
        // 补丁只修改私有副本；回调 panic 时不留下部分更新的共享引擎。
        let (mut cached, revision) = {
            let cache = self.engine_cache.read();
            let Some(cached) = cache.peek(key) else {
                return PatchOutcome::Missing;
            };
            if cached.index_mtime != expected_mtime {
                return PatchOutcome::Stale;
            }
            (cached.clone(), self.revision())
        };
        let _changed = f(&mut cached.engine);
        let mut cache = self.engine_cache.write();
        if self.revision() != revision {
            return PatchOutcome::Stale;
        }
        cached.index_mtime = new_mtime;
        cache.put(key.clone(), cached);
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.clear_root_queries(&key.0);
        PatchOutcome::Applied
    }

    /// Store a search engine in the cache. Evicts oldest entry if at capacity.
    pub fn put_engine(&self, key: (PathBuf, String), cached: CachedSearchEngine) {
        let mut cache = self.engine_cache.write();
        // LruCache 自己负责淘汰最久未用的条目，不再手工随机丢一个。
        cache.put(key.clone(), cached);
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.clear_root_queries(&key.0);
    }

    fn clear_root_queries(&self, root: &Path) {
        let mut queries = self.query_cache.write();
        let keys: Vec<_> = queries
            .iter()
            .filter(|(key, _)| key.0 == root)
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            queries.pop(&key);
        }
    }

    /// 编辑发生后立即失效结果和引擎令牌，不等 index.json 写盘。
    pub fn invalidate_root(&self, root: &Path) {
        let mut engines = self.engine_cache.write();
        for ((path, _), cached) in engines.iter_mut() {
            if path == root {
                cached.index_mtime = None;
            }
        }
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.clear_root_queries(root);
    }

    /// 根注销时释放其引擎及结果，不影响其他根。
    pub fn remove_root(&self, root: &Path) {
        let mut engines = self.engine_cache.write();
        engines.retain(|(path, _), _| path != root);
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.clear_root_queries(root);
    }

    /// 查询计算期间若发生失效，禁止把旧结果重新塞回缓存。
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// 仅发布基于同一缓存修订计算出的查询。
    pub fn put_query_if_revision(
        &self,
        key: (PathBuf, String, Option<SystemTime>),
        output: String,
        revision: u64,
    ) {
        let mut queries = self.query_cache.write();
        if self.revision() == revision {
            queries.put(key, output);
        }
    }

    /// Look up a cached query result.
    pub fn get_query(&self, key: &(PathBuf, String, Option<SystemTime>)) -> Option<String> {
        self.query_cache.write().get(key).cloned()
    }

    /// Store a query result in the LRU cache.
    pub fn put_query(&self, key: (PathBuf, String, Option<SystemTime>), output: String) {
        self.query_cache.write().put(key, output);
    }

    /// Clear all caches.
    pub fn clear(&self) {
        self.engine_cache.write().clear();
        self.query_cache.write().clear();
    }
}

impl Default for SearchEngineCacheManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::context::chunking::CodeChunk;
    use std::time::Duration;

    fn test_engine(paths: &[&str]) -> SearchEngine {
        let mut engine = SearchEngine::new();
        for path in paths {
            engine.add_document(
                path.to_string(),
                vec![CodeChunk {
                    content: format!("fn marker_for_{}() {{}}", path.replace(['/', '.'], "_")),
                    start_line: 1,
                    end_line: 1,
                    context_header: None,
                }],
            );
        }
        engine
    }

    fn key(name: &str) -> (PathBuf, String) {
        (PathBuf::from(name), "f1b1t1".to_string())
    }

    /// 触发侧语言闸门的数据源：缓存里有没有中文 token。
    ///
    /// 判据错了，两个方向都会出事：
    /// - 说"有中文"而实际没有 → 闸门放行 → 中文查询继续白打（事故原样）；
    /// - 说"没有中文"而实际有 → 闸门拦下 → 中文代码库里的中文注释搜不到。
    #[test]
    fn root_has_cjk_token_reports_the_index_language() {
        let cache = SearchEngineCacheManager::new();
        // 用真实目录：生产路径上缓存的键是 **canonical** 路径，
        // 查��也是 canonical —— 键与查法不一致就会永远查不到。
        let dir = std::env::temp_dir().join("starcode_lang_gate_test");
        let _ = std::fs::create_dir_all(&dir);
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());

        // 还没缓存引擎 → 不知道（None），调用方据此放行。
        assert_eq!(
            cache.root_has_cjk_token(&dir),
            None,
            "没有缓存引擎时必须报 None，不能谎报'没有中文'"
        );

        // 纯英文索引。
        cache.put_engine(
            (canonical.clone(), "f1b1t1".to_string()),
            CachedSearchEngine {
                engine: test_engine(&["a.rs"]),
                index_mtime: Some(SystemTime::now()),
            },
        );
        assert_eq!(
            cache.root_has_cjk_token(&dir),
            Some(false),
            "纯英文索引必须报 false"
        );

        // 另一个项目根不受影响。
        assert_eq!(
            cache.root_has_cjk_token(Path::new("/proj/other")),
            None,
            "别的项目根不该命中本项目的引擎"
        );
    }

    #[test]
    fn root_has_cjk_token_detects_chinese_content() {
        let cache = SearchEngineCacheManager::new();
        let dir = std::env::temp_dir().join("starcode_lang_gate_cjk_test");
        let _ = std::fs::create_dir_all(&dir);
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());

        let mut engine = SearchEngine::new();
        engine.add_document(
            "a.rs".to_string(),
            vec![CodeChunk {
                content: "// 错误处理入口".to_string(),
                start_line: 1,
                end_line: 1,
                context_header: None,
            }],
        );
        cache.put_engine(
            (canonical, "f1b1t1".to_string()),
            CachedSearchEngine {
                engine,
                index_mtime: Some(SystemTime::now()),
            },
        );

        assert_eq!(
            cache.root_has_cjk_token(&dir),
            Some(true),
            "含中文注释的索引必须报 true"
        );
    }

    /// 本设计最隐蔽的正确性点：**无操作补丁也必须盖 mtime**。
    ///
    /// 变更文件全是不可索引类型时（比如只动了 `target/` 或 `.svg`），补丁
    /// 什么都没改。如果此时不盖 mtime，`get_engine` 就永远不命中 →
    /// 查询路径每轮都判定"引擎过期" → 触发一次刷新 → 又什么都没改 →
    /// 下一轮再触发。这是活锁，不是慢。
    #[test]
    fn no_op_patch_still_stamps_mtime() {
        let cache = SearchEngineCacheManager::new();
        let k = key("/proj/noop");
        let t0 = SystemTime::now();
        let t1 = t0 + Duration::from_secs(5);

        cache.put_engine(
            k.clone(),
            CachedSearchEngine {
                engine: test_engine(&["a.rs"]),
                index_mtime: Some(t0),
            },
        );
        assert!(
            cache.get_engine(&k, Some(t1)).is_none(),
            "新 mtime 下不该命中"
        );

        // 闭包返回 false：没有任何实际改动。
        let outcome = cache.patch_engine(&k, Some(t0), Some(t1), |_| false);
        assert_eq!(outcome, PatchOutcome::Applied);

        assert!(
            cache.get_engine(&k, Some(t1)).is_some(),
            "无操作补丁后必须以新 mtime 命中，否则查询路径会陷入刷新活锁"
        );
        assert_eq!(cache.engine_meta(&k).unwrap().index_mtime, Some(t1));
    }

    #[test]
    fn stale_token_is_rejected_without_touching_the_engine() {
        let cache = SearchEngineCacheManager::new();
        let k = key("/proj/stale");
        let t0 = SystemTime::now();
        cache.put_engine(
            k.clone(),
            CachedSearchEngine {
                engine: test_engine(&["a.rs"]),
                index_mtime: Some(t0),
            },
        );

        // 调用方手里的令牌与缓存当前 mtime 不符 —— 说明有别的构建抢先落地。
        let wrong = Some(t0 + Duration::from_secs(1));
        assert_eq!(
            cache.patch_engine(&k, wrong, wrong, |_| true),
            PatchOutcome::Stale
        );

        // Stale 时引擎与 mtime 都不能被碰，否则会覆盖掉赢家那次的成果。
        assert_eq!(cache.engine_meta(&k).unwrap().index_mtime, Some(t0));
        assert_eq!(cache.engine_meta(&k).unwrap().doc_count, 1);
    }

    #[test]
    fn missing_key_reports_missing() {
        let cache = SearchEngineCacheManager::new();
        assert_eq!(
            cache.patch_engine(&key("/proj/absent"), None, None, |_| true),
            PatchOutcome::Missing
        );
    }

    /// mtime 为 None（index.json 从未写过）时 `get_engine` 不应命中 ——
    /// 没有令牌就没有并发校验，此时必须回退全量重建。
    #[test]
    fn root_invalidation_removes_same_query_and_engine_for_only_that_root() {
        let cache = SearchEngineCacheManager::new();
        let root_a = PathBuf::from("/project/a");
        let root_b = PathBuf::from("/project/b");
        let t0 = SystemTime::now();
        for root in [&root_a, &root_b] {
            let key = (root.clone(), "engine".to_string());
            cache.put_engine(
                key,
                CachedSearchEngine {
                    engine: test_engine(&["src.rs"]),
                    index_mtime: Some(t0),
                },
            );
            cache.put_query(
                (root.clone(), "same query".into(), Some(t0)),
                format!("{} old", root.display()),
            );
        }

        cache.invalidate_root(&root_a);

        assert_eq!(
            cache.get_query(&(root_a.clone(), "same query".into(), Some(t0))),
            None
        );
        assert!(cache
            .get_engine(&(root_a, "engine".into()), Some(t0))
            .is_none());
        assert_eq!(
            cache
                .get_query(&(root_b.clone(), "same query".into(), Some(t0)))
                .as_deref(),
            Some("/project/b old")
        );
        assert!(cache
            .get_engine(&(root_b, "engine".into()), Some(t0))
            .is_some());
    }

    #[test]
    fn query_computed_before_invalidation_cannot_be_published_afterward() {
        let cache = SearchEngineCacheManager::new();
        let root = PathBuf::from("/project/revision");
        let revision = cache.revision();
        cache.invalidate_root(&root);
        cache.put_query_if_revision((root.clone(), "q".into(), None), "old".into(), revision);
        assert_eq!(cache.get_query(&(root, "q".into(), None)), None);
    }

    /// 热点引擎不能被随机淘汰：引擎缓存必须是真正的 LRU。
    #[test]
    fn engine_cache_evicts_least_recently_used_not_hot_entries() {
        let cache = SearchEngineCacheManager::new();
        let mtime = Some(SystemTime::now());

        for i in 0..MAX_CACHED_ENGINES {
            cache.put_engine(
                key(&format!("/proj/{i}")),
                CachedSearchEngine {
                    engine: test_engine(&["a.rs"]),
                    index_mtime: mtime,
                },
            );
        }

        // 0 号刚被访问，成为最近使用项。
        assert!(cache.get_engine(&key("/proj/0"), mtime).is_some());

        // 再插入一项触发淘汰：被淘汰的应当是最久未用的 1 号，而不是 0 号。
        cache.put_engine(
            key(&format!("/proj/{}", MAX_CACHED_ENGINES)),
            CachedSearchEngine {
                engine: test_engine(&["a.rs"]),
                index_mtime: mtime,
            },
        );
        assert!(
            cache.get_engine(&key("/proj/0"), mtime).is_some(),
            "最近访问的引擎必须留在缓存里"
        );
        assert!(
            cache.get_engine(&key("/proj/1"), mtime).is_none(),
            "最久未用的引擎应当被淘汰"
        );
    }

    #[test]
    fn engine_without_mtime_never_hits() {
        let cache = SearchEngineCacheManager::new();
        let k = key("/proj/nomtime");
        cache.put_engine(
            k.clone(),
            CachedSearchEngine {
                engine: test_engine(&["a.rs"]),
                index_mtime: None,
            },
        );

        assert!(cache.get_engine(&k, None).is_none());
        assert!(cache.get_engine(&k, Some(SystemTime::now())).is_none());
        // 但 serve-stale 仍然拿得到它 —— 旧引擎总比没有强。
        assert!(cache.get_engine_stale(&k).is_some());
    }
}
