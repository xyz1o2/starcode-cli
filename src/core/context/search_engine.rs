use super::chunking::CodeChunk;
use std::collections::{HashMap, HashSet};

// ── Scoring weights ───────────────────────────────────────────────────────────
// All tunable multipliers live here.  Change a constant once; it applies
// everywhere the formula is used.
mod weights {
    // ── Phrase-match boosts ──────────────────────────────────────────────────
    pub const PHRASE_IN_CONTENT: f64 = 1.8;
    pub const PHRASE_IN_HEADER: f64 = 1.6;
    pub const PHRASE_IN_PATH: f64 = 1.45;

    // ── Core-term coverage boosts ────────────────────────────────────────────
    pub const FULL_CORE_COVERAGE: f64 = 1.35;
    pub const PARTIAL_COVERAGE_BASE: f64 = 0.85;
    pub const PARTIAL_COVERAGE_SCALE: f64 = 0.35;

    // ── Structural boosts ────────────────────────────────────────────────────
    pub const HEADER_TERM_MATCH: f64 = 1.5;
    pub const PATH_TERM_MATCH: f64 = 1.2;
    pub const NAMED_DEFINITION_BOOST: f64 = 1.2; // chunk has a context_header

    // ── Penalties ────────────────────────────────────────────────────────────
    pub const LARGE_CHUNK: f64 = 0.92;
    pub const LARGE_CHUNK_LINES: usize = 120;
    pub const SMALL_SNIPPET_PENALTY: f64 = 0.5;
    pub const SMALL_SNIPPET_LINES: usize = 3;

    // ── Result shaping ───────────────────────────────────────────────────────
    pub const MAX_MATCHED_TERMS: usize = 12;
    pub const MAX_SIGNALS: usize = 6;

    // ── File diversity decay (diminishing returns per file) ──────────────────
    pub const FILE_DIVERSITY_DECAY: [f64; 5] = [1.00, 0.85, 0.65, 0.40, 0.25];

    // ── Indexing ─────────────────────────────────────────────────────────────
    pub const MIN_TOKEN_LEN: usize = 2;

    /// 英文停用词 —— 不进倒排表。
    ///
    /// 以前没有停用词表，于是 `the` `is` `in` `and` `an` `it` 这些词全都
    /// 进了索引。它们的 IDF 本该很低（几乎每个文件都有），但**数量巨大**：
    /// 一个 500 行的文件里 `the` 可能出现 200 次，tf 一乘就把分数带跑了。
    ///
    /// 实测症状：搜「permission gate」，排第一的结果 `Matched terms` 是
    /// `an, and, docs, in, is, it, no, permission, rs, star, to, with` ——
    /// 十二个匹配词里十个是噪声。
    ///
    /// 中英文各自的虚词表分开维护：英文停用词不能误伤中文，
    /// 中文虚词也不能误伤英文标识符。
    pub const EN_STOPWORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "did", "do", "does",
        "for", "from", "had", "has", "have", "he", "her", "here", "him", "his", "how", "i", "if",
        "in", "into", "is", "it", "its", "me", "my", "no", "not", "of", "on", "or", "our", "out",
        "over", "own", "s", "she", "should", "so", "some", "such", "than", "that", "the", "their",
        "them", "then", "there", "these", "they", "this", "those", "to", "up", "very", "was", "we",
        "were", "what", "when", "where", "which", "while", "who", "whom", "why", "will", "with",
        "would", "you", "your", "us", "am", "been", "being", "does", "doing", "done", "each",
        "few", "more", "most", "other", "same", "shall", "should", "some", "such", "only", "just",
        "also", "any", "both", "because", "before", "between", "during", "through", "under",
        "until", "against", "about", "above", "below", "down", "off", "again", "further", "then",
        "once",
    ];

    /// 中文虚词 —— 单字与双字的高频功能词。
    ///
    /// 与英文停用词分开：中文虚词在代码里几乎不出现（代码标识符是英文），
    /// 但**中文注释**里满是它们。不滤掉的话，查「在哪里」会把所有含
    /// 「在」的注释都拉进来。
    pub const CJK_STOPWORDS: &[&str] = &[
        "的", "了", "和", "是", "在", "有", "我", "你", "他", "她", "它", "们", "这", "那", "哪",
        "个", "什", "么", "怎", "么", "样", "吗", "呢", "吧", "啊", "与", "及", "或", "而", "但",
        "却", "就", "都", "还", "也", "很", "太", "更", "最", "会", "能", "要", "把", "被", "给",
        "让", "从", "到", "向", "对", "于", "为", "以", "其", "此", "该", "着", "过", "地", "得",
        "之", "并", "且", "如", "若", "所", "因", "由", "请", "帮", "我", "想", "要", "看", "查",
        "找", "下", "一下",
    ];
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub file_path: String,
    pub chunk: CodeChunk,
    pub score: f64,
    pub matches: Vec<String>,
    pub signals: Vec<String>,
}

/// 单个已索引文档。`doc_id` 就是它在 `SearchEngine::documents` 里的下标，
/// 因此删除时必须做 swap-remove + 重映射（见 `remove_document`）。
#[derive(Clone)]
struct DocumentEntry {
    path: String,
    chunks: Vec<CodeChunk>,
    /// 该文档是否贡献过任何 CJK token。
    ///
    /// 单独记在文档上，是为了让 `cjk_doc_count` 能在删除时**精确**递减 ——
    /// 只留一个全局 sticky 布尔的话，删掉最后一个中文文档后标志仍是 true，
    /// 而诊断会据此说"这个代码库有中文"，那是在骗模型。
    has_cjk: bool,
}

#[derive(Clone)]
pub struct SearchEngine {
    // Inverted index: word -> list of (doc_id, chunk_id)
    index: HashMap<String, Vec<(usize, usize)>>,
    // Document storage: doc_id (positional) -> entry
    documents: Vec<DocumentEntry>,
    // 路径 → doc_id 反查表，供增量 upsert/remove 定位文档。
    // 不变量：`path_to_doc` 的键集与 `documents` 的 path 集一一对应。
    path_to_doc: HashMap<String, usize>,
    // Document frequencies: word -> count of documents containing it
    doc_freqs: HashMap<String, usize>,
    // 贡献了 CJK token 的文档数。`has_cjk_token` 由它派生（`> 0`），
    // 这样删除文档时能精确递减，而不是留一个永不复位的 sticky 布尔。
    cjk_doc_count: usize,
    // 注意：没有 `total_docs` 字段 —— 它由 `documents.len()` 派生。
    // 维护一个独立计数器在增量删除下极易与实际文档数脱节，而 IDF 依赖它。
}

#[derive(Debug)]
struct QueryProfile {
    base_terms: Vec<String>,
    expanded_terms: Vec<String>,
    phrases: Vec<String>,
}

/// 该字符是否属于「需要按字切分」的语言（CJK 表意文字 + 日文假名 + 谚文）。
///
/// **单一事实源** —— 以前这个判定在 `search_engine.rs` 和
/// `tool_call_builders.rs` 各写了一份，且两处范围不同：
/// 索引侧含假名与谚文，关键词侧只有基本汉字区。于是"提取时算中文、
/// 索引时不算中文"的 token 会凭空消失，而两边谁也说不清。
///
/// 现在只有这一个定义，两侧都调它。
pub fn is_cjk_char(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF   // 平假名 / 片假名
        | 0x3400..=0x4DBF // 扩展 A
        | 0x4E00..=0x9FFF // 基本区
        | 0xF900..=0xFAFF // 兼容表意文字
        | 0xAC00..=0xD7AF // 谚文音节
        | 0x20000..=0x2A6DF // 扩展 B
    )
}

/// Options controlling the search behaviour.
#[derive(Debug, Clone)]
pub struct SearchOptions {
    /// When true, co-occurrence expansion adds related terms to the query.
    /// When false, only the base query tokens are used (exact mode).
    pub expand: bool,
    /// When true, the per-file diversity decay is skipped, keeping raw scores.
    /// Useful when results will be fused with other strategies via RRF.
    pub skip_diversity: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            expand: true,
            skip_diversity: false,
        }
    }
}

impl SearchOptions {
    /// Exact match mode: no expansion, no diversity decay (for RRF fusion).
    pub const fn exact() -> Self {
        Self {
            expand: false,
            skip_diversity: true,
        }
    }

    /// Full search with expansion but no diversity decay (for RRF fusion).
    pub const fn expanded_no_diversity() -> Self {
        Self {
            expand: true,
            skip_diversity: true,
        }
    }
}

/// 一次查询的诊断信息。
///
/// 零结果本身不是可执行信息 —— 模型只会把 "No relevant code found" 理解成
/// "这个功能不存在"。诊断把"为什么没命中"拆成几种可区分的原因，
/// 每一种都能对应一个明确的下一步动作。
#[derive(Debug, Clone)]
pub struct QueryDiagnosis {
    /// 查询的 base_terms 有多少比例在倒排表里存在（0.0~1.0）。
    pub term_coverage: f64,
    /// 索引里是否含有任何 CJK token。
    pub index_has_cjk_token: bool,
    /// 索引里 CJK token 占比。
    pub index_cjk_token_ratio: f64,
    /// 所有 base_terms 是否都是 CJK 词（不含英文）。
    pub query_is_pure_cjk: bool,
}

impl Default for SearchEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchEngine {
    pub fn new() -> Self {
        Self {
            index: HashMap::new(),
            documents: Vec::new(),
            path_to_doc: HashMap::new(),
            doc_freqs: HashMap::new(),
            cjk_doc_count: 0,
        }
    }

    /// 当前文档数。IDF 用它做分母，所以必须是派生值而非独立计数器。
    pub fn total_docs(&self) -> usize {
        self.documents.len()
    }

    /// 文档数（别名，供状态展示）。
    pub fn doc_count(&self) -> usize {
        self.documents.len()
    }

    /// 索引里是否存在任何 CJK token。
    ///
    /// 用于零结果分类：如果用户查询是纯 CJK 而 `has_cjk_token == false`，
    /// 说明索引是纯英文代码库，查询词在数学上不可能命中 —— 这是零结果的一个
    /// 明确、可解释的原因，也是触发侧需要知道的信息。
    pub fn has_cjk_token(&self) -> bool {
        self.cjk_doc_count > 0
    }

    /// 该查询的 base_terms 有多少比例在索引里实际存在（召回率）。
    ///
    /// 0.0 = 每个词都查无此人，1.0 = 所有词都在倒排表里。用于区分
    /// "查询词有效但恰好没命中" 与 "查询词本身就不在索引里"。
    pub fn term_coverage(&self, terms: &[String]) -> f64 {
        if terms.is_empty() {
            return 0.0;
        }
        let covered = terms
            .iter()
            .filter(|t| self.index.contains_key(t.as_str()))
            .count();
        covered as f64 / terms.len() as f64
    }

    /// 该索引里 CJK token 占总 token 数的比例（0~1）。
    ///
    /// 索引几乎全是英文代码时 <0.05，混有大量中文注释/文档时明显更高。
    pub fn cjk_token_ratio(&self) -> f64 {
        let total: usize = self.index.values().map(|v| v.len()).sum();
        if total == 0 {
            return 0.0;
        }
        let cjk: usize = self
            .index
            .iter()
            .filter(|(t, _)| t.chars().any(Self::is_cjk_char))
            .map(|(_, v)| v.len())
            .sum();
        cjk as f64 / total as f64
    }

    /// 索引里最常见的**标识符**（按文档数排序）。
    ///
    /// 用途：给查询改写当"词表锚点"（lexical anchoring）。中文需求要翻成
    /// 英文标识符，光靠模型猜会猜偏 —— "缺点" 可能被译成
    /// `limitation`/`drawback`/`weakness`，而这个仓库实际用的是
    /// `gap`/`known_issues`/`todo`。把仓库自己的词摆进提示词，模型就能
    /// **挑仓库真有的词**，而不是凭空造词。
    ///
    /// 对标 Windsurf FastContext 的做法：*Lexical Anchoring — extract exact
    /// candidate filenames, path tokens, and literal terms from the local repo*，
    /// 然后 *pass local chunks, anchors, and the hotspot map to [the model]*。
    ///
    /// 只收"长得像标识符"的词（含 `_` 或含大写字母）；纯英文单词（注释里
    /// 的 the/handle/error）不算 —— 那是词，不是这个仓库的**命名**。
    pub fn identifier_vocabulary(&self, limit: usize) -> Vec<String> {
        let mut candidates: Vec<(String, usize)> = self
            .index
            .keys()
            .filter(|token| {
                token.chars().count() >= 4
                    && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && (token.contains('_') || token.chars().any(|c| c.is_ascii_uppercase()))
            })
            .map(|token| {
                let df = self.doc_freqs.get(token).copied().unwrap_or(1);
                (token.clone(), df)
            })
            .collect();
        // 文档数多的词更可能是这个仓库的"主干命名"；同频按字典序，保证稳定。
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        candidates.truncate(limit);
        candidates.into_iter().map(|(token, _)| token).collect()
    }

    /// 从一组查询词算诊断信息。
    pub fn diagnosis_from_terms(&self, terms: &[String]) -> QueryDiagnosis {
        // "纯 CJK" = 每个词都含 CJK 字符，且不含任何 ASCII 字母。
        // 只有 ASCII 数字/符号不算英文词，但也不算 CJK 词，所以整体判定
        // 仍然是"这个词是中文的"。
        let query_is_pure_cjk = !terms.is_empty()
            && terms.iter().all(|t| {
                t.chars().any(Self::is_cjk_char) && !t.chars().any(|c| c.is_ascii_alphabetic())
            });
        QueryDiagnosis {
            term_coverage: self.term_coverage(terms),
            index_has_cjk_token: self.has_cjk_token(),
            index_cjk_token_ratio: self.cjk_token_ratio(),
            query_is_pure_cjk,
        }
    }

    /// 所有已索引文档内容的总字节数（供预算核算与状态展示）。
    pub fn total_bytes(&self) -> u64 {
        self.documents
            .iter()
            .flat_map(|doc| doc.chunks.iter())
            .map(|chunk| chunk.content.len() as u64)
            .sum()
    }

    /// 该路径是否已在索引中。
    /// 取某个文件的所有 chunk。
    ///
    /// 字面召回通道需要它：ripgrep 命中的是**文件**，而检索结果是**块**。
    /// 没有这个转换，字面命中但语义没召回的文件就只能带一个空块进结果 ——
    /// 那等于没有召回。
    pub fn document_chunks(&self, path: &str) -> Vec<CodeChunk> {
        self.path_to_doc
            .get(path)
            .and_then(|doc_id| self.documents.get(*doc_id))
            .map(|entry| entry.chunks.clone())
            .unwrap_or_default()
    }

    pub fn contains_document(&self, path: &str) -> bool {
        self.path_to_doc.contains_key(path)
    }

    /// 单个文档占用的字节数（0 表示不在索引里）。
    ///
    /// 增量补丁用它算"重写会先释放多少预算" —— 没有这个数字，
    /// 把 5 MB 文件重写成同样 5 MB 就会被误判成"新增 5 MB"而撞上限。
    pub fn document_bytes(&self, path: &str) -> u64 {
        self.path_to_doc
            .get(path)
            .and_then(|&doc_id| self.documents.get(doc_id))
            .map(|doc| doc.chunks.iter().map(|c| c.content.len() as u64).sum())
            .unwrap_or(0)
    }

    /// 索引某个文档的**全部**去重词集（所有 chunk 的并集）。
    /// doc_freqs 的增减口径必须与插入时一致，否则删除会留下幽灵词频。
    fn document_words(&self, doc_id: usize) -> HashSet<String> {
        let Some(doc) = self.documents.get(doc_id) else {
            return HashSet::new();
        };
        let mut words = HashSet::new();
        for chunk in &doc.chunks {
            words.extend(self.chunk_words(&doc.path, chunk));
        }
        words
    }

    /// 单个 chunk 的可检索词集。
    ///
    /// 插入与删除**共用**这一个分词口径 —— 两边各写一份是增量索引最经典的
    /// bug 来源（加入的词和移除的词不一致 → doc_freqs 单向漂移）。
    fn chunk_words(&self, path: &str, chunk: &CodeChunk) -> HashSet<String> {
        let mut searchable_text = String::new();
        searchable_text.push_str(path);
        searchable_text.push('\n');
        if let Some(header) = &chunk.context_header {
            searchable_text.push_str(header);
            searchable_text.push('\n');
        }
        searchable_text.push_str(&chunk.content);

        self.tokenize(&searchable_text).into_iter().collect()
    }

    /// 插入一个文档，不做去重（内部用）。
    fn insert_document(&mut self, file_path: String, chunks: Vec<CodeChunk>) {
        let doc_id = self.documents.len();
        self.path_to_doc.insert(file_path.clone(), doc_id);

        let mut doc_words = HashSet::new();
        let mut doc_has_cjk = false;
        for (chunk_id, chunk) in chunks.iter().enumerate() {
            for word in self.chunk_words(&file_path, chunk) {
                // 先判 CJK 再收进 `doc_words`：`insert` 会把 `word` 移走，
                // 之后再用 `word.chars()` 就是 use-after-move。
                if word.chars().any(Self::is_cjk_char) {
                    doc_has_cjk = true;
                }
                self.index
                    .entry(word.clone())
                    .or_default()
                    .push((doc_id, chunk_id));
                doc_words.insert(word);
            }
        }
        if doc_has_cjk {
            self.cjk_doc_count += 1;
        }
        for word in doc_words {
            *self.doc_freqs.entry(word).or_default() += 1;
        }

        self.documents.push(DocumentEntry {
            path: file_path,
            chunks,
            has_cjk: doc_has_cjk,
        });
    }

    /// 加入文档。同路径重复调用等价于替换（upsert），不会产生重复文档。
    pub fn add_document(&mut self, file_path: String, chunks: Vec<CodeChunk>) {
        self.upsert_document(file_path, chunks);
    }

    /// 插入或替换一个文档。已存在则先移除再插入。
    pub fn upsert_document(&mut self, file_path: String, chunks: Vec<CodeChunk>) {
        self.remove_document(&file_path);
        self.insert_document(file_path, chunks);
    }

    /// 替换已存在文档的内容。文档不存在时插入并返回 `false`。
    pub fn replace_document(&mut self, file_path: String, chunks: Vec<CodeChunk>) -> bool {
        let existed = self.remove_document(&file_path);
        self.insert_document(file_path, chunks);
        existed
    }

    /// 移除一个文档。返回它此前是否存在。
    ///
    /// 用 swap-remove 保持 `documents` 稠密（读路径 `search_with_options` 直接
    /// 下标访问，不能有墓碑），代价是必须重映射被换到 `removed_id` 位置的文档。
    pub fn remove_document(&mut self, file_path: &str) -> bool {
        let Some(removed_id) = self.path_to_doc.remove(file_path) else {
            return false;
        };

        // 1. 递减 doc_freqs，并清掉该文档在倒排表里的 posting。
        for word in self.document_words(removed_id) {
            if let Some(df) = self.doc_freqs.get_mut(&word) {
                *df = df.saturating_sub(1);
                if *df == 0 {
                    self.doc_freqs.remove(&word);
                }
            }
            if let Some(postings) = self.index.get_mut(&word) {
                postings.retain(|&(doc_id, _)| doc_id != removed_id);
                if postings.is_empty() {
                    self.index.remove(&word);
                }
            }
        }

        // 2. swap-remove：末尾元素填坑，并修正它的 doc_id。
        let last_id = self.documents.len() - 1;
        let removed_had_cjk = self.documents[removed_id].has_cjk;
        self.documents.swap_remove(removed_id);
        if removed_had_cjk {
            self.cjk_doc_count = self.cjk_doc_count.saturating_sub(1);
        }
        if removed_id != last_id {
            // 被移动的文档现在位于 removed_id，倒排表里的 doc_id 必须跟着改。
            let moved_path = self.documents[removed_id].path.clone();
            self.path_to_doc.insert(moved_path.clone(), removed_id);
            self.remap_postings(last_id, removed_id);
        }

        true
    }

    /// 把倒排表里所有 `old_id` 的 posting 改写成 `new_id`。
    fn remap_postings(&mut self, old_id: usize, new_id: usize) {
        for postings in self.index.values_mut() {
            for posting in postings.iter_mut() {
                if posting.0 == old_id {
                    posting.0 = new_id;
                }
            }
        }
    }

    /// 测试用：doc_freqs 快照（有序，便于断言全量与增量口径一致）。
    #[cfg(test)]
    pub(crate) fn doc_freqs_snapshot(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = self
            .doc_freqs
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        out.sort();
        out
    }

    /// 测试用：已索引路径列表（有序）。比只比数量强得多 —— 数量相同但
    /// 张冠李戴（swap-remove 重映射写错的典型症状）会被它抓出来。
    #[cfg(test)]
    pub(crate) fn document_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self.documents.iter().map(|d| d.path.clone()).collect();
        out.sort();
        out
    }

    /// 自检：倒排表、doc_freqs、path_to_doc 三者与 documents 一致。
    /// 仅测试使用 —— 增量删除的簿记错误全在这里暴露。
    #[cfg(test)]
    pub(crate) fn verify_invariants(&self) -> Result<(), String> {
        if self.path_to_doc.len() != self.documents.len() {
            return Err(format!(
                "path_to_doc 有 {} 项，documents 有 {} 项",
                self.path_to_doc.len(),
                self.documents.len()
            ));
        }
        for (expected_id, doc) in self.documents.iter().enumerate() {
            match self.path_to_doc.get(&doc.path) {
                Some(&id) if id == expected_id => {}
                other => {
                    return Err(format!(
                        "路径 {} 期望 doc_id {}，实际 {:?}",
                        doc.path, expected_id, other
                    ))
                }
            }
        }

        // 倒排表里不能出现越界或指向错误文档的 posting。
        for (word, postings) in &self.index {
            if postings.is_empty() {
                return Err(format!("词 {} 有空 posting 列表", word));
            }
            for &(doc_id, chunk_id) in postings {
                let doc = self
                    .documents
                    .get(doc_id)
                    .ok_or_else(|| format!("词 {} 的 posting 指向越界 doc_id {}", word, doc_id))?;
                if chunk_id >= doc.chunks.len() {
                    return Err(format!(
                        "词 {} 的 posting 指向越界 chunk_id {}（文档 {} 只有 {} 个 chunk）",
                        word,
                        chunk_id,
                        doc.path,
                        doc.chunks.len()
                    ));
                }
            }
        }

        // doc_freqs 必须等于"包含该词的文档数"。
        let mut expected_df: HashMap<String, usize> = HashMap::new();
        for doc_id in 0..self.documents.len() {
            for word in self.document_words(doc_id) {
                *expected_df.entry(word).or_default() += 1;
            }
        }
        if expected_df != self.doc_freqs {
            return Err(format!(
                "doc_freqs 不一致：期望 {} 项，实际 {} 项",
                expected_df.len(),
                self.doc_freqs.len()
            ));
        }

        Ok(())
    }

    /// Search with default options (full expansion, with diversity decay).
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchResult> {
        self.search_with_options(query, limit, &SearchOptions::default())
    }

    /// Search with explicit options to control expansion and result shaping.
    pub fn search_with_options(
        &self,
        query: &str,
        limit: usize,
        options: &SearchOptions,
    ) -> Vec<SearchResult> {
        let profile = self.build_query_profile(query);
        if profile.base_terms.is_empty() {
            return Vec::new();
        }

        // Choose which terms to score: expanded (full) or base (exact).
        let scoring_terms: &[String] = if options.expand {
            &profile.expanded_terms
        } else {
            &profile.base_terms
        };

        // Score map: (doc_id, chunk_id) -> score
        let mut scores: HashMap<(usize, usize), f64> = HashMap::new();

        for word in scoring_terms {
            if let Some(postings) = self.index.get(word) {
                // IDF Calculation
                let df = *self.doc_freqs.get(word).unwrap_or(&1);
                // Smoothed IDF keeps meaningful positive scores even in tiny corpora.
                let idf = ((self.total_docs() as f64 + 1.0) / (df as f64 + 1.0)).ln() + 1.0;

                // TF = number of times this term appears in the chunk (postings
                // list may contain the same (doc,chunk) pair multiple times).
                let mut tf_map: HashMap<(usize, usize), f64> = HashMap::new();
                for &(doc_id, chunk_id) in postings {
                    *tf_map.entry((doc_id, chunk_id)).or_default() += 1.0;
                }
                for ((doc_id, chunk_id), tf) in tf_map {
                    *scores.entry((doc_id, chunk_id)).or_default() += tf * idf;
                }
            }
        }

        // Convert scores to results
        let mut results: Vec<SearchResult> = scores
            .into_iter()
            .map(|((doc_id, chunk_id), score)| {
                let DocumentEntry { path, chunks, .. } = &self.documents[doc_id];
                let chunk = chunks[chunk_id].clone();

                let mut final_score = score;
                let path_lower = path.to_lowercase();
                let chunk_lower = chunk.content.to_lowercase();
                let header_lower = chunk
                    .context_header
                    .clone()
                    .unwrap_or_default()
                    .to_lowercase();
                let searchable_lower = format!("{}\n{}\n{}", path_lower, header_lower, chunk_lower);

                // Boost score when user phrasing appears directly in code, header, or path.
                for phrase in &profile.phrases {
                    if chunk_lower.contains(phrase) {
                        final_score *= weights::PHRASE_IN_CONTENT;
                    }
                    if header_lower.contains(phrase) {
                        final_score *= weights::PHRASE_IN_HEADER;
                    }
                    if path_lower.contains(phrase) {
                        final_score *= weights::PHRASE_IN_PATH;
                    }
                }

                let matched_core_count = profile
                    .base_terms
                    .iter()
                    .filter(|w| searchable_lower.contains(w.as_str()))
                    .count();
                let core_coverage = matched_core_count as f64 / profile.base_terms.len() as f64;

                // Strongly prefer chunks that cover the full intent, not just one synonym.
                if matched_core_count == profile.base_terms.len() {
                    final_score *= weights::FULL_CORE_COVERAGE;
                } else {
                    final_score *= weights::PARTIAL_COVERAGE_BASE
                        + core_coverage * weights::PARTIAL_COVERAGE_SCALE;
                }

                // Boost score if context header matches query.
                for word in &profile.base_terms {
                    if header_lower.contains(word) {
                        final_score *= weights::HEADER_TERM_MATCH;
                    }
                }

                // Boost score if file path matches query.
                for word in &profile.base_terms {
                    if path_lower.contains(word) {
                        final_score *= weights::PATH_TERM_MATCH;
                    }
                }

                // Tiny snippets rarely carry enough context to be useful alone.
                let chunk_lines = chunk.end_line.saturating_sub(chunk.start_line) + 1;
                if chunk_lines < weights::SMALL_SNIPPET_LINES {
                    final_score *= weights::SMALL_SNIPPET_PENALTY;
                }

                // Large chunks are often less focused than function-sized chunks.
                if chunk_lines > weights::LARGE_CHUNK_LINES {
                    final_score *= weights::LARGE_CHUNK;
                }

                // Boost chunks that represent a named definition (function/class/struct).
                // SmartChunker sets context_header only for identifiable definitions,
                // making this a language-agnostic signal of structural importance.
                if chunk.context_header.is_some() {
                    final_score *= weights::NAMED_DEFINITION_BOOST;
                }

                let mut matched_terms: Vec<String> = profile
                    .base_terms
                    .iter()
                    .chain(profile.expanded_terms.iter())
                    .filter(|w| searchable_lower.contains(w.as_str()))
                    .cloned()
                    .collect();
                matched_terms.sort();
                matched_terms.dedup();
                if matched_terms.len() > weights::MAX_MATCHED_TERMS {
                    matched_terms.truncate(weights::MAX_MATCHED_TERMS);
                }

                let signals = Self::match_signals(
                    &profile,
                    &path_lower,
                    &header_lower,
                    &chunk_lower,
                    matched_core_count,
                    chunk_lines,
                    chunk.context_header.is_some(),
                );

                SearchResult {
                    file_path: path.clone(),
                    chunk,
                    score: final_score,
                    matches: matched_terms,
                    signals,
                }
            })
            .collect();

        // Sort by score desc
        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        // Diversify results: apply diminishing-returns scoring per file.
        // This replaces a hard MAX_HITS_PER_FILE cap with a softer decay,
        // keeping strong matches visible across files while still promoting breadth.
        // Skip diversity when the caller plans to fuse multiple result sets,
        // as RRF naturally handles diversity across strategies.
        if !options.skip_diversity {
            let mut per_file_hits: HashMap<String, usize> = HashMap::new();
            for res in &mut results {
                let hits = per_file_hits.entry(res.file_path.clone()).or_insert(0);
                let decay = weights::FILE_DIVERSITY_DECAY.get(*hits).copied().unwrap_or(
                    weights::FILE_DIVERSITY_DECAY[weights::FILE_DIVERSITY_DECAY.len() - 1],
                );
                res.score *= decay;
                *hits += 1;
            }

            // Re-sort after applying decay
            results.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }

        results.truncate(limit);
        results
    }

    fn build_query_profile(&self, query: &str) -> QueryProfile {
        let base_terms = self.tokenize(query);
        let expanded_terms = self.expand_query_terms(query, &base_terms);
        let query_lower = query.to_lowercase();
        let phrases = Self::extract_query_phrases(&query_lower, &base_terms);
        QueryProfile {
            base_terms,
            expanded_terms,
            phrases,
        }
    }

    /// 只提取 base_terms —— 供诊断使用，不跑扩写。
    pub fn extract_base_terms(&self, query: &str) -> Vec<String> {
        self.tokenize(query)
    }

    /// Expand query terms using **co-occurrence within the actual index**.
    ///
    /// For each base term we look at the top-N chunks that contain it, collect
    /// all tokens from those chunks, and add the most frequently co-occurring
    /// ones as expansion terms.  This is completely domain-agnostic: the
    /// expansions come from the project being searched, not from a hard-coded
    /// vocabulary list.
    fn expand_query_terms(&self, _query: &str, base_terms: &[String]) -> Vec<String> {
        // Caps that keep expansion fast and focused.
        const MAX_SAMPLE_CHUNKS: usize = 8; // chunks to sample per query term
        const MIN_COOCCURRENCE: usize = 2; // a token must appear in ≥2 sampled chunks
        const MAX_EXPANSIONS: usize = 20; // total extra terms added

        let mut expanded: HashSet<String> = base_terms.iter().cloned().collect();
        let mut cooccur: HashMap<String, usize> = HashMap::new();

        for term in base_terms {
            let postings = match self.index.get(term) {
                Some(p) => p,
                None => continue,
            };

            for &(doc_id, chunk_id) in postings.iter().take(MAX_SAMPLE_CHUNKS) {
                let chunks = match self.documents.get(doc_id) {
                    Some(d) => &d.chunks,
                    None => continue,
                };
                let chunk = match chunks.get(chunk_id) {
                    Some(c) => c,
                    None => continue,
                };

                // Collect tokens from chunk content + header
                let mut text = chunk.content.clone();
                if let Some(h) = &chunk.context_header {
                    text.push('\n');
                    text.push_str(h);
                }
                for token in self.tokenize(&text) {
                    if !expanded.contains(&token) {
                        *cooccur.entry(token).or_default() += 1;
                    }
                }
            }
        }

        // Pick the most frequent co-occurring tokens that appear in enough chunks
        let mut ranked: Vec<(String, usize)> = cooccur
            .into_iter()
            .filter(|(_, count)| *count >= MIN_COOCCURRENCE)
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1));

        for (token, _) in ranked.into_iter().take(MAX_EXPANSIONS) {
            expanded.insert(token);
        }

        let mut out: Vec<String> = expanded.into_iter().collect();
        out.sort();
        out
    }

    fn tokenize(&self, text: &str) -> Vec<String> {
        let mut out = HashSet::new();
        for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
            // CJK 连续段单独处理：中文没有空格，整段会被切成**一个** token
            // （「错误处理」→ `["错误处理"]`）。于是查「错误」时，代码里写的是
            // `handle_error` 就永远命中不了 —— 跨语言召回直接归零。
            //
            // 这里用 bigram + 单字切分，不需要词典也不需要外部依赖：
            // 「错误处理」→ `错误` `误处` `处理` + `错` `误` `处` `理`。
            // bigram 承载主要的区分度，单字兜住「处」这种单独出现的字。
            let (cjk_parts, non_cjk) = Self::split_cjk(raw);
            for part in cjk_parts {
                Self::push_cjk_tokens(&mut out, &part);
            }

            for part in non_cjk {
                let part_lower = part.to_lowercase();
                Self::push_token(&mut out, &part_lower);

                for sub in part_lower.split(['_', '-']) {
                    Self::push_token(&mut out, sub);
                }

                for sub in Self::split_camel_case(&part) {
                    Self::push_token(&mut out, &sub);
                }
            }
        }

        Self::strip_stopwords(&mut out);

        let mut tokens: Vec<String> = out.into_iter().collect();
        tokens.sort();
        tokens
    }

    /// 把一段文本拆成「CJK 连续段」与「非 CJK 段」。
    ///
    /// CJK 判定覆盖中日韩表意文字与假名 —— 这些语言都不靠空格分词，
    /// 拉丁字母与数字则继续走原来的按分隔符 + camelCase 的路径。
    fn split_cjk(text: &str) -> (Vec<String>, Vec<String>) {
        let mut cjk = Vec::new();
        let mut other = Vec::new();
        let mut current = String::new();
        // 当前累积段是不是 CJK 段 —— 收尾时要按它决定 push 到哪一边
        let mut current_is_cjk = false;

        for ch in text.chars() {
            let is_cjk = Self::is_cjk_char(ch);
            if is_cjk != current_is_cjk {
                if !current.is_empty() {
                    if current_is_cjk {
                        cjk.push(std::mem::take(&mut current));
                    } else {
                        other.push(std::mem::take(&mut current));
                    }
                }
                current_is_cjk = is_cjk;
            }
            current.push(ch);
        }
        if !current.is_empty() {
            if current_is_cjk {
                cjk.push(current);
            } else {
                other.push(current);
            }
        }
        (cjk, other)
    }

    /// 该字符是否属于「需要按字切分」的语言。
    fn is_cjk_char(ch: char) -> bool {
        is_cjk_char(ch)
    }

    /// 把一段 CJK 文本切成检索 token。
    ///
    /// 同时产出三种形态：
    /// - **整串**（「错误处理」）—— 原文里就这么写时精确命中
    /// - **bigram**（「错误」「误处」「处理」）—— 主要的区分度来源
    /// - **单字**（「错」「误」…）—— 兜住只出现一次的字
    ///
    /// 单字会让倒排表膨胀，但短查询（「不动」）只有单字能兜住；召回优先，
    /// 精度交给 RRF 融合与重排阶段消化。
    fn push_cjk_tokens(tokens: &mut HashSet<String>, text: &str) {
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() {
            return;
        }

        // 整串
        tokens.insert(text.to_string());

        // bigram
        if chars.len() >= 2 {
            for window in chars.windows(2) {
                tokens.insert(window.iter().collect());
            }
        }

        // 单字（兜底召回）
        //
        // 之前只有 len >= 3 时才产出单字，理由是"避免短词噪声淹没倒排表"。
        // 但这导致 2 字查询（「又不」「不动」）只产出整串，命中不了代码里
        // 单独出现的「不」或「动」—— 短查询反而召回更差。
        //
        // 现在**所有** CJK 段都产出单字。噪声由融合与重排阶段消化，
        // 而不是在召回阶段提前丢弃（丢掉就再也找不回来了）。
        for ch in &chars {
            tokens.insert(ch.to_string());
        }
    }

    fn push_token(tokens: &mut HashSet<String>, token: &str) {
        let token = token.trim_matches('_').trim_matches('-');
        if token.chars().count() >= weights::MIN_TOKEN_LEN {
            tokens.insert(token.to_string());
        }
    }

    /// 该 token 是否是停用词（英文虚词 / 中文虚词）。
    fn is_stopword(token: &str) -> bool {
        weights::EN_STOPWORDS.contains(&token) || weights::CJK_STOPWORDS.contains(&token)
    }

    /// 从 token 集合里剔除停用词。
    ///
    /// **整集合都是停用词时原样保留** —— 否则查「the」或「是什么」
    /// 会得到空查询，直接零命中。宁可召回一堆噪声，也好过没有结果。
    fn strip_stopwords(tokens: &mut HashSet<String>) {
        if tokens.iter().all(|t| Self::is_stopword(t)) {
            return;
        }
        tokens.retain(|t| !Self::is_stopword(t));
    }

    fn split_camel_case(raw: &str) -> Vec<String> {
        let mut parts = Vec::new();
        let mut current = String::new();
        let mut prev_lower_or_digit = false;

        for ch in raw.chars() {
            if ch == '_' || ch == '-' {
                if !current.is_empty() {
                    parts.push(current.to_lowercase());
                    current.clear();
                }
                prev_lower_or_digit = false;
                continue;
            }

            if ch.is_uppercase() && prev_lower_or_digit && !current.is_empty() {
                parts.push(current.to_lowercase());
                current.clear();
            }

            current.push(ch);
            prev_lower_or_digit = ch.is_lowercase() || ch.is_ascii_digit();
        }

        if !current.is_empty() {
            parts.push(current.to_lowercase());
        }

        parts
    }

    fn extract_query_phrases(query_lower: &str, base_terms: &[String]) -> Vec<String> {
        let mut phrases = HashSet::new();
        let normalized = query_lower.trim();
        if normalized.chars().count() > 3 {
            phrases.insert(normalized.to_string());
        }

        for window in base_terms.windows(2) {
            phrases.insert(window.join(" "));
            phrases.insert(window.join("_"));
            phrases.insert(window.join("-"));
        }

        let mut out: Vec<String> = phrases.into_iter().collect();
        out.sort();
        out
    }

    fn match_signals(
        profile: &QueryProfile,
        path_lower: &str,
        header_lower: &str,
        chunk_lower: &str,
        matched_core_count: usize,
        chunk_lines: usize,
        has_named_definition: bool,
    ) -> Vec<String> {
        let mut signals = Vec::new();

        if matched_core_count == profile.base_terms.len() {
            signals.push("covers all core query terms".to_string());
        } else if matched_core_count > 0 {
            signals.push(format!(
                "covers {}/{} core query terms",
                matched_core_count,
                profile.base_terms.len()
            ));
        }
        if profile.phrases.iter().any(|p| header_lower.contains(p)) {
            signals.push("query phrase appears in symbol/header".to_string());
        }
        if profile.phrases.iter().any(|p| chunk_lower.contains(p)) {
            signals.push("query phrase appears in code".to_string());
        }
        if profile.base_terms.iter().any(|t| path_lower.contains(t)) {
            signals.push("file path matches query terms".to_string());
        }
        if chunk_lines < weights::SMALL_SNIPPET_LINES {
            signals.push(format!(
                "tiny snippet < {} lines",
                weights::SMALL_SNIPPET_LINES
            ));
        }
        if has_named_definition {
            signals.push("named definition (function/class/struct)".to_string());
        }

        if signals.len() > weights::MAX_SIGNALS {
            signals.truncate(weights::MAX_SIGNALS);
        }
        signals
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::context::chunking::CodeChunk;

    fn chunk(content: &str) -> CodeChunk {
        CodeChunk {
            content: content.to_string(),
            start_line: 1,
            end_line: 1,
            context_header: None,
        }
    }

    /// CJK 分词：整串 + bigram + 单字。
    ///
    /// 中文没有空格，整段被切成**一个** token 是字法检索最大的短板 ——
    /// 「错误处理」和「错误」互相搜不到。Bigram 是无词典方案里区分度最高的
    /// 切法：既不引入外部依赖，也不会像单字那样把倒排表撑爆。
    #[test]
    fn cjk_text_is_split_into_bigrams_and_singles() {
        let engine = SearchEngine::new();
        let tokens = engine.tokenize("错误处理");

        // 整串保留 —— 原文里就这么写时能精确命中
        assert!(tokens.contains(&"错误处理".to_string()));
        // bigram —— 主要区分度来源
        assert!(tokens.contains(&"错误".to_string()));
        assert!(tokens.contains(&"处理".to_string()));
        assert!(tokens.contains(&"误处".to_string()));
        // 单字 —— 兜住只出现一次的字
        assert!(tokens.contains(&"错".to_string()));
    }

    /// 两字词也要产出单字兜底。
    ///
    /// 旧策略（len >= 3 才出单字）让「限流」只能整串命中；代码里写成
    /// 「限」+「流」分散出现时零召回。召回阶段宁可多给候选，排序交给
    /// RRF 融合与重排。
    #[test]
    fn short_cjk_terms_still_emit_single_char_fallbacks() {
        let engine = SearchEngine::new();
        let tokens = engine.tokenize("限流");
        assert!(
            tokens.contains(&"限流".to_string()),
            "整串必须保留：{tokens:?}"
        );
        assert!(
            tokens.contains(&"限".to_string()),
            "单字兜底必须保留：{tokens:?}"
        );
        assert!(
            tokens.contains(&"流".to_string()),
            "单字兜底必须保留：{tokens:?}"
        );
    }

    /// 英文分词路径不能被 CJK 改动影响。
    ///
    /// 这条是回归防线：CJK 支持是加法，不是替换 —— 原来的
    /// 「按分隔符切 + 拆 snake_case + 拆 camelCase」必须一字不改。
    #[test]
    fn ascii_tokenization_is_unchanged() {
        let engine = SearchEngine::new();
        let tokens = engine.tokenize("user authentication");
        assert_eq!(
            tokens,
            vec!["authentication".to_string(), "user".to_string()]
        );

        let snake = engine.tokenize("handle_error");
        assert!(snake.contains(&"handle".to_string()));
        assert!(snake.contains(&"error".to_string()));
        assert!(snake.contains(&"handle_error".to_string()));

        let camel = engine.tokenize("parseConfig");
        assert!(camel.contains(&"parse".to_string()));
        assert!(camel.contains(&"config".to_string()));
    }

    /// 混合文本：中文段与英文段各走各的路径，不互相污染。
    #[test]
    fn mixed_script_text_splits_on_script_boundaries() {
        let engine = SearchEngine::new();
        let tokens = engine.tokenize("错误 handle_error");
        assert!(tokens.contains(&"错误".to_string()));
        assert!(tokens.contains(&"handle".to_string()));
        assert!(tokens.contains(&"error".to_string()));
    }

    // ── 零结果诊断 ────────────────────────────────────────────────────────
    //
    // 事故根因（旧 tool-io-token-audit §1.3）：中文提问撞纯英文代码库，
    // 词法检索必然零命中。以前工具只回一句 "No relevant code found" ——
    // 模型读到的信息量等同于"这个功能不存在"，于是换个说法再问一遍，
    // 换个说法再问一遍。诊断要回答的是**为什么没命中**。

    /// 纯英文索引 + 纯中文查询 = 数学上零命中，诊断必须点破这一点。
    #[test]
    fn cjk_query_against_an_english_index_is_diagnosed_as_a_language_mismatch() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["fn handle_error() {}"]);

        let terms = engine.extract_base_terms("错误处理");
        let diagnosis = engine.diagnosis_from_terms(&terms);

        assert!(
            diagnosis.query_is_pure_cjk,
            "纯中文查询必须被认出来：{diagnosis:?}"
        );
        assert!(
            !diagnosis.index_has_cjk_token,
            "纯英文索引不该有 CJK token：{diagnosis:?}"
        );
        assert_eq!(
            diagnosis.term_coverage, 0.0,
            "中文词在英文索引里一个都不存在：{diagnosis:?}"
        );
    }

    /// 反向：索引里有中文注释时，中文查询**可能**命中，不该被判成语言不匹配。
    ///
    /// 这是闸门的另一半 —— 只在"确定不可能命中"时才拦，否则会把一次
    /// 本该成功的检索也毙掉。
    #[test]
    fn a_chinese_index_is_not_diagnosed_as_a_language_mismatch() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["// 错误处理的入口在这里"]);

        assert!(
            engine.has_cjk_token(),
            "索引里有中文注释时必须报告 has_cjk_token"
        );
        let terms = engine.extract_base_terms("错误处理");
        let diagnosis = engine.diagnosis_from_terms(&terms);
        assert!(
            diagnosis.index_has_cjk_token,
            "有中文的索引不该被判成语言不匹配：{diagnosis:?}"
        );
    }

    /// 删掉唯一的中文文档后，"这个代码库有中文"必须变成 false。
    ///
    /// 以前这是一个 sticky 布尔：设过就永远是真的。于是删掉中文注释之后，
    /// 诊断仍然说"索引里有中文" —— 那是在骗模型，而且方向恰好相反
    /// （真实情况是更该提示语言不匹配了）。
    #[test]
    fn removing_the_only_chinese_document_clears_the_cjk_flag() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["// 错误处理"]);
        assert!(engine.has_cjk_token());

        assert!(engine.remove_document("a.rs"));
        assert!(
            !engine.has_cjk_token(),
            "删掉唯一的中文文档后不该还声称索引里有中文"
        );
        engine.verify_invariants().unwrap();
    }

    /// 英文查询不该被当成纯中文 —— 判据是有没有 ASCII 字母，不是"有没有 CJK"。
    #[test]
    fn an_english_query_is_never_pure_cjk() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["fn handle_error() {}"]);

        for query in ["handle_error", "retry backoff", "错误处理 retry"] {
            let terms = engine.extract_base_terms(query);
            let diagnosis = engine.diagnosis_from_terms(&terms);
            assert!(
                !diagnosis.query_is_pure_cjk,
                "含英文的查询 {query:?} 不该被判成纯中文：{diagnosis:?}"
            );
        }
    }

    /// 关键词在索引里存在但没命中时，覆盖率必须如实反映 —— 这是区分
    /// 「查询词根本不存在」与「查询词存在但排名不够」的唯一依据。
    #[test]
    fn term_coverage_reflects_which_query_words_exist() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["fn handle_error() {}"]);

        let all_present = engine.term_coverage(&["handle".to_string(), "error".to_string()]);
        assert!(
            (all_present - 1.0).abs() < f64::EPSILON,
            "两个词都在索引里，覆盖率必须是 1.0：{all_present}"
        );

        let half = engine.term_coverage(&["handle".to_string(), "nonexistent".to_string()]);
        assert!(
            (half - 0.5).abs() < f64::EPSILON,
            "只有一个词在索引里，覆盖率必须是 0.5：{half}"
        );

        assert_eq!(engine.term_coverage(&[]), 0.0, "空词表没有覆盖率可言");
    }

    fn doc(engine: &mut SearchEngine, path: &str, words: &[&str]) {
        engine.add_document(path.to_string(), vec![chunk(&words.join(" "))]);
    }

    #[test]
    fn upsert_does_not_duplicate_documents() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["alpha"]);
        doc(&mut engine, "a.rs", &["beta"]);

        assert_eq!(engine.doc_count(), 1, "同路径重复 add 必须是替换，不是追加");
        assert_eq!(engine.total_docs(), 1);
        // 旧内容的词必须被清掉。漏清的症状是"改了文件还能搜到旧实现" ——
        // 而且 doc_freqs 会单向上漂，永不回落。
        assert!(
            engine.search("alpha", 10).is_empty(),
            "替换后旧内容不该还能搜到"
        );
        assert_eq!(engine.search("beta", 10).len(), 1);
        engine.verify_invariants().unwrap();
    }

    /// swap-remove 的重映射 —— 整个增量索引里最容易写错的一处。
    /// 删除中间文档时末尾文档会被换到坑位，倒排表里的 doc_id 必须跟着改；
    /// 写错的症状是"剩余文档搜不到"或"搜到的 chunk 属于别的文件"。
    #[test]
    fn swap_remove_remaps_the_moved_document() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["alpha"]);
        doc(&mut engine, "b.rs", &["bravo"]);
        doc(&mut engine, "c.rs", &["charlie"]);
        doc(&mut engine, "d.rs", &["delta"]);

        assert!(engine.remove_document("b.rs"));
        engine.verify_invariants().unwrap();

        assert_eq!(engine.document_paths(), vec!["a.rs", "c.rs", "d.rs"]);
        // d.rs 被 swap 进了 b.rs 原来的槽位，必须仍然可搜到且归属正确。
        let hits = engine.search("delta", 10);
        assert_eq!(hits.len(), 1, "被 swap 的文档不能丢");
        assert_eq!(hits[0].file_path, "d.rs", "被 swap 的文档不能张冠李戴");
    }

    #[test]
    fn removing_unknown_document_is_a_noop() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["alpha"]);

        assert!(!engine.remove_document("nope.rs"));
        assert_eq!(engine.doc_count(), 1);
        engine.verify_invariants().unwrap();
    }

    #[test]
    fn doc_freqs_drop_to_zero_and_word_is_dropped() {
        let mut engine = SearchEngine::new();
        doc(&mut engine, "a.rs", &["uniquetoken"]);

        assert!(engine
            .doc_freqs_snapshot()
            .iter()
            .any(|(w, _)| w == "uniquetoken"));
        assert!(engine.remove_document("a.rs"));
        // 递减到 0 必须删 key —— 否则留下永不归零的幽灵词频，
        // IDF 分母被抬高，查询打分整体漂移。
        assert!(
            !engine
                .doc_freqs_snapshot()
                .iter()
                .any(|(w, _)| w == "uniquetoken"),
            "词频归零后必须删掉 key"
        );
        engine.verify_invariants().unwrap();
    }

    #[test]
    fn document_bytes_tracks_content_and_vanishes_on_remove() {
        let mut engine = SearchEngine::new();
        let content = "fn sized() {}";
        doc(&mut engine, "a.rs", &[content]);

        // 预算口径 = chunk content 字节，不是文件字节。
        assert_eq!(engine.document_bytes("a.rs"), content.len() as u64);
        assert_eq!(engine.total_bytes(), content.len() as u64);
        assert_eq!(engine.document_bytes("missing.rs"), 0);

        engine.remove_document("a.rs");
        assert_eq!(engine.document_bytes("a.rs"), 0);
        assert_eq!(engine.total_bytes(), 0);
    }
}
