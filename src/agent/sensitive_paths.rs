//! 敏感文件防护 —— agent 工具调用前的一道「询问」门闸。
//!
//! 权限演进史：它先给 `Read(.env*)` 建议写 deny 规则，
//! 后来 Bash 的 `grep -r` / 重定向读取也开始被拦（issue #45200 记录了这次
//! 反转），再到 Grep 出现过按模式绕过读出密码的系列 issue（#57525/#44379）。
//! 教训是：只挡一个工具挡不住，必须挡在所有工具公共的参数入口上。
//!
//! 这里做的比 deny 温和一档：**每次都弹询问**（ask 语义），不是拒绝——
//! 用户可能就是想让 agent 帮忙改 `.env`。但有两点必须钉死：
//! - 会话级/持久级授权**不能降级它**：`AllowSession`/`ProceedAlways`
//!   不落库，下一个碰敏感文件的调用照样弹框（见 `tool_executor::record_approval`）；
//! - Bash 走 `command` 字符串解析：tree-sitter-bash 拆成子命令逐段检查
//!   （`&& || ; | |& & 换行`、`for/while/if/case` 主体、子 shell、命令替换、
//!   进程替换、`bash -c`/`eval` 字符串），重定向目标也算被访问的路径；
//!   `cat .env` 会命中，`cat .environment` 不会。
//!
//! 环境变量退出机制：`STAR_SENSITIVE_FILE_ASK=0` 整体关闭（0/false/off）。
//!
//! - Grep 的文件过滤模式与 `dir_path` 别名也纳入门闸：`include_pattern`（及
//!   `file_pattern`/`include`/`Glob`/`glob` 别名）、`exclude_pattern`、
//!   `file_types`（元素转成 `*.<ext>`）只要可能匹配敏感文件名（`*.env`、
//!   `**/.env*`、`*`、`**/*`）就按动态命中询问；字面量敏感名（`include_pattern=".env"`）
//!   按直接敏感命中。`exclude_pattern` 走同一规则（保守，宁可多问一次）；
//!   不可能命中的模式（`*.rs`、`src/**/*.ts`）放行。只对 `Grep` 生效。
//!   注意：不带任何模式、只给目录的 `Grep` 仍会按 walker 口径读到目录下的
//!   隐藏文件，本模块不据此弹框（否则每次普通搜索都要确认）。
//!
//! 两个边界语义（都是有意的，不是漏）：
//! - **只读结果缓存会短路第二次同参数读取**：`Read .env` 第二次命中
//!   tool cache 时连 `pass_gate` 都不进，直接返回已读内容 —— 内容已在
//!   上下文里，不算「新的一次访问」。第一次被拒（未缓存）时不会有这个
//!   效果，再读还是要弹。
//! - MCP 工具不扫：schema 形态未知，强扫的误报远多于拦下的暴露。
//! - Bash 的赋值、选项与相邻引号拼接也扫描；同一条命令内用字面量绑定的变量
//!   （`for t in a b` 的循环变量、`NAME=字面量`）视为惰性不弹框，但字面量值
//!   本身仍查敏感文件名；无法静态判断的变量/命令展开（`$(...)`、反引号、
//!   进程替换、未绑定变量出现在路径或读写命令参数）保守要求确认。
//! - 动态展开细化规则（2027-01）：
//!   * 纯输出命令（`echo`/`printf`/`pwd`/`true`/`false`/`:`）参数里的未绑定变量
//!     不算命中；其中的命令替换只有在内部全部是只读/纯输出命令时才不算命中
//!     （`echo $(ls)` 不命中；`echo $(rm -rf x)`、`echo $(cat .env)` 仍命中）。
//!   * 只读命令分两类：元数据类（`ls`/`stat`/`du`/`tree`/`basename`/`realpath`/
//!     `which`/...）允许未绑定变量与循环变量；内容读取类（`cat`/`head`/`tail`/
//!     `wc`/`sort`/`uniq`/`grep`/`rg`/...）只允许由**非敏感通配列表**产生的
//!     循环变量，未绑定变量（`cat $FILE`）与命令替换（`cat $(echo x)`）仍按
//!     动态命中。
//!   * `find`/`fd` 默认按元数据只读命令处理；出现 `-delete`/`-fprint*`/`-fls`
//!     或 `-exec`/`-execdir`/`-x`/`-X` 等动作时按动态命中，除非 exec 目标是
//!     只读命令且被安全过滤器约束（`-name`/`-iname`/`-path`，fd 另有 `-e`/`-g`；
//!     过滤器通配不得能匹配敏感文件名）。`find` 的过滤器必须在 exec 之前且
//!     不得用 `-o`/`!` 组合；exec 段里的字面量敏感路径按具体类别命中，
//!     未绑定变量按动态命中。因此 `find . -exec cat {} +`、
//!     `find . -execdir cat {} +`、`fd -x cat {}`、`find . -exec cat .env \;`
//!     命中；`find . -name '*.rs' -exec cat {} +`、`fd -e rs -x cat {}` 不命中。
//!   * `xargs`：按其后的目标命令判定（失败关闭）。先扫一遍全部字面量参数，
//!     敏感路径（含 `-a FILE`/`--arg-file` 的取值）返回具体类别；目标是只读命令
//!     （`READ_ONLY_EXEC_TARGETS`）或纯输出命令时放行，但管道上一段若是没有
//!     安全过滤器的 `find`/`fd`（`find . | xargs cat`），只读目标也按动态命中；
//!     目标是写/非只读命令（`rm`/`sh`/`python`...）、没有目标命令（`xargs -0`）
//!     或目标含展开（`xargs $CMD`）一律动态命中且不可保存。目标之后的参数按
//!     只读内容策略检查（`xargs cat $FILE` 动态命中）。解释器 `-c` 字符串递归解析。
//!   * 通配列表本身若可能匹配敏感文件名（`*`、`*.env` 等）仍按动态命中；
//!     `for d in src/*/` 这类目录通配不视为敏感列表，`$d` 在只读命令里可用。
//!   * 解析失败、语法错误、超过长度/节点/子命令/嵌套上限一律按动态命中（失败关闭）。
//!     脚本、编码路径和解释器仍可能隐藏访问，不能替代 OS 隔离。
//!
//! 与 `compact::post_compact_cleanup` 的 sensitive_patterns 不同：
//! 那边是**内容**脱敏（把已读进上下文的 api_key 值抹掉），这里是
//! **访问路径**门控（根本不让你读）。两者互补，口径不必共用。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// `.env.<模板后缀>` 的豁免集合：这些是给用户照抄的模板，里面没有真密钥。
/// 注意只豁免**精确同名**，`.env.example.local` 这种背了后缀的仍算敏感。
const ENV_TEMPLATE_SUFFIXES: [&str; 4] = ["example", "template", "sample", "dist"];

/// SSH 私钥的 stem 集合：`id_rsa`、`id_rsa.bak`、`id_rsa1` 都算；
/// `id_rsa.pub` 是公钥，不算。
const KEY_STEMS: [&str; 3] = ["id_rsa", "id_ed25519", "id_ecdsa"];

/// 敏感门控开关：默认开启，`STAR_SENSITIVE_FILE_ASK=0` 显式关闭。
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| parse_flag(std::env::var("STAR_SENSITIVE_FILE_ASK").ok().as_deref()))
}

/// 开关解析：`0/false/off` 关，其余（含未设置）开。提出来单独测，
/// 因为 `enabled()` 用 OnceLock 缓存全局值，测试里没法动态改环境变量。
fn parse_flag(raw: Option<&str>) -> bool {
    raw.map(|v| {
        let v = v.to_lowercase();
        !(v == "0" || v == "false" || v == "off")
    })
    .unwrap_or(true)
}

/// 判断一个 basename（文件名，不含目录）是否命中敏感清单。
///
/// 口径（与用户确认的一致）：
/// - `.env` 精确 + `.env.*` 前缀，豁免 `.env.example/.template/.sample/.dist`；
/// - `*.pem`（大小写不敏感：Windows 文件系统本身就不区分）；
/// - `.git-credentials`；
/// - `id_rsa*` / `id_ed25519*` / `id_ecdsa*`，跳过 `.pub`；
/// - **只认 basename**，任何目录下的都算——`.env` 挪进 `config/` 还是密钥。
///
/// 返回命中类别（用于卡片文案），`None` 表示不敏感。
fn sensitive_basename(name: &str) -> Option<&'static str> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let lower = name.to_ascii_lowercase();

    if lower == ".env" {
        return Some(".env");
    }
    if let Some(rest) = lower.strip_prefix(".env.") {
        if !ENV_TEMPLATE_SUFFIXES.contains(&rest) {
            return Some(".env.*");
        }
        return None;
    }
    if lower.ends_with(".pem") {
        return Some("*.pem");
    }
    if lower == crate::core::utils::paths::GIT_CREDENTIALS_FILE {
        return Some(crate::core::utils::paths::GIT_CREDENTIALS_FILE);
    }
    for stem in KEY_STEMS {
        if let Some(rest) = lower.strip_prefix(stem) {
            if rest.is_empty() {
                return Some(SSH_KEY_KIND);
            }
            // `id_rsa.pub` 是公钥放行；其余尾巴（.bak/.old/.old1/ombia）一律算私钥
            if rest != ".pub" {
                return Some(SSH_KEY_KIND);
            }
        }
    }
    None
}

const SSH_KEY_KIND: &str = "SSH private key (id_rsa/id_ed25519/id_ecdsa)";

/// 取一个**路径或文件名**的 basename 并判断。
fn sensitive_path(path: &str) -> Option<&'static str> {
    let path = path.trim().trim_matches(|c| c == '"' || c == '\'');
    if path.is_empty() {
        return None;
    }
    // 参数可能来自任意平台；不能假设 Unix Path 会识别 Windows 分隔符。
    sensitive_basename(path.rsplit(['/', '\\']).next().unwrap_or(path))
}

/// Bash 命令长度上限（字符数）：超过按「无法静态判断」处理，不截断后继续匹配。
const MAX_COMMAND_CHARS: usize = 10_000;
/// AST 节点上限：防止病态输入导致遍历退化。
const MAX_NODES: usize = 50_000;
/// 子命令（simple command）数量上限。
const MAX_COMMANDS: usize = 1_024;
/// 嵌套递归上限：`bash -c` / `eval` / 命令替换超过层数即判动态。
const MAX_DEPTH: usize = 16;

const DYNAMIC: &str = "dynamic shell expansion";

/// 纯输出命令：参数里出现未绑定变量不访问文件，不要求确认。
const PURE_OUTPUT_COMMANDS: [&str; 6] = ["echo", "printf", "pwd", "true", "false", ":"];

/// 只读元数据命令：只列目录/读元信息，不读取文件内容，也不写文件。
/// 参数里的未绑定变量和循环变量都不视为敏感访问。
const READ_ONLY_METADATA_COMMANDS: [&str; 14] = [
    "ls", "ll", "stat", "file", "du", "df", "tree", "basename", "dirname", "realpath", "readlink",
    "which", "type", "cut",
];

/// 只读内容命令：不写文件，但会读取参数指定文件的内容。
/// 只放行由非敏感通配列表产生的循环变量；未绑定变量（`cat $FILE`）仍按动态命中。
const READ_ONLY_CONTENT_COMMANDS: [&str; 13] = [
    "cat", "head", "tail", "wc", "sort", "uniq", "column", "diff", "cmp", "grep", "egrep", "fgrep",
    "rg",
];

/// `find -exec` 目标可接受的只读命令（元数据与内容读取两类并集）。
const READ_ONLY_EXEC_TARGETS: [&str; 27] = [
    "ls", "ll", "stat", "file", "du", "df", "tree", "basename", "dirname", "realpath", "readlink",
    "which", "type", "cut", "cat", "head", "tail", "wc", "sort", "uniq", "column", "diff", "cmp",
    "grep", "egrep", "fgrep", "rg",
];

/// 单个命令的参数展开策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgPolicy {
    /// 纯输出命令：未绑定变量、循环变量与只读命令替换都不命中。
    PureOutput,
    /// 只读元数据命令：未绑定变量与循环变量不命中，命令替换仍命中。
    ReadOnlyMetadata,
    /// 只读内容命令：只有非敏感通配列表产生的循环变量不命中。
    ReadOnlyContent,
    /// `find` / `fd`：元数据策略 + 写动作/exec 目标额外检查。
    ReadOnlyFind,
    /// 其余命令：任何动态展开都命中。
    Strict,
}

impl ArgPolicy {
    fn allows_unbound(self) -> bool {
        matches!(
            self,
            Self::PureOutput | Self::ReadOnlyMetadata | Self::ReadOnlyFind
        )
    }

    fn allows_loop_var(self) -> bool {
        !matches!(self, Self::Strict)
    }

    fn allows_substitution(self) -> bool {
        matches!(self, Self::PureOutput)
    }

    fn for_command(base: &str) -> Self {
        if PURE_OUTPUT_COMMANDS.contains(&base) {
            Self::PureOutput
        } else if base == "find" || base == "fd" {
            Self::ReadOnlyFind
        } else if READ_ONLY_METADATA_COMMANDS.contains(&base) {
            Self::ReadOnlyMetadata
        } else if READ_ONLY_CONTENT_COMMANDS.contains(&base) {
            Self::ReadOnlyContent
        } else {
            Self::Strict
        }
    }
}

/// 代表性敏感文件名：用于判断通配模式是否可能匹配敏感文件。
const SENSITIVE_GLOB_SAMPLES: [&str; 7] = [
    ".env",
    ".env.local",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "key.pem",
    ".git-credentials",
];

/// fd 的扩展名过滤是否安全：扩展名是确定字面量、不含路径分隔符与通配，
/// 且拼出的 `*.<ext>` 不可能匹配敏感文件名（`pem`、`env`、`git-credentials` 等）。
/// 隐藏文件开关（`-H/--hidden`）不改变文件名匹配口径，不参与判定。
fn fd_extension_is_safe(ext: &str) -> bool {
    if ext.is_empty() || ext.contains(['/', '\\', '*', '?', '[', ']']) {
        return false;
    }
    glob_pattern_is_safe(&format!("*.{ext}"))
}

/// 通配模式是否可能匹配任一敏感文件名。模式无法解析时按不安全处理（失败关闭）。
fn glob_pattern_is_safe(pattern: &str) -> bool {
    let basename = pattern.rsplit(['/', '\\']).next().unwrap_or(pattern);
    if !has_unescaped_glob(basename) {
        return check_literal_path(pattern).is_none();
    }
    let Ok(glob) = glob::Pattern::new(basename) else {
        return false;
    };
    !SENSITIVE_GLOB_SAMPLES
        .iter()
        .any(|sample| glob.matches_with(sample, glob_match_options()))
}

/// 敏感样例匹配口径：大小写不敏感、`*` 不要求字面分隔符、不要求字面前导点
/// （`.env` 这种点开头文件名也要能被 `*`/`*.env` 命中，否则漏判）。
fn glob_match_options() -> glob::MatchOptions {
    glob::MatchOptions {
        case_sensitive: false,
        require_literal_separator: false,
        require_literal_leading_dot: false,
    }
}

/// `for x in <pattern>` 列表里的通配是否安全：
/// 以 `/` 结尾的是目录通配（变量指向目录，目录本身不是敏感文件），其余按
/// 敏感文件通配判定。
fn glob_list_is_safe(pattern: &str) -> bool {
    if pattern.ends_with('/') || pattern.ends_with('\\') {
        return true;
    }
    glob_pattern_is_safe(pattern)
}

/// shell 解释器：`bash -c '<字符串>'` 等后面的字符串要递归解析。
const SHELL_INTERPRETERS: [&str; 8] = ["bash", "sh", "zsh", "dash", "ksh", "fish", "ash", "mksh"];

/// 只改变执行环境的包装命令：剥离后按实际命令检查。
const WRAPPER_COMMANDS: [&str; 11] = [
    "sudo", "doas", "command", "builtin", "time", "nohup", "nice", "exec", "env", "timeout", "npx",
];

/// 把命令按语法解析后逐段检查。
///
/// 解析器是 tree-sitter-bash（与仓库其它 AST 能力共用 tree-sitter 0.27）。
/// 与旧实现（整条命令纯分词 + 全局 `$` 标记）的区别：
/// 1. 按 `&& || ; | |& & 换行`、`for/while/if/case` 主体、子 shell、命令替换、
///    进程替换、`bash -c` / `eval` 字符串拆成子命令逐段检查；
/// 2. 重定向目标（`> >> < 2> <<<` 等）也按被访问路径检查；
/// 3. 动态展开细化：同一条命令内由字面量绑定的变量（`for t in a b` 的循环
///    变量、`NAME=字面量`）视为惰性；但字面量值本身仍查敏感文件名。
///    未绑定变量出现在命令名、重定向目标、非纯输出命令的参数，以及
///    `$(...)` / 反引号 / 进程替换一律按动态命中；
/// 4. 失败关闭：语法错误、超过长度/节点/子命令/嵌套上限 → 动态命中。
pub(super) fn command_hit(command: &str) -> Option<&'static str> {
    command_hit_depth(command, 0)
}

fn command_hit_depth(command: &str, depth: usize) -> Option<&'static str> {
    if depth > MAX_DEPTH || command.chars().count() > MAX_COMMAND_CHARS {
        return Some(DYNAMIC);
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .is_err()
    {
        return Some(DYNAMIC);
    }
    let Some(tree) = parser.parse(command, None) else {
        return Some(DYNAMIC);
    };
    let root = tree.root_node();
    // 语法错误不继续猜：ERROR 节点里可能藏着引号外的元字符。
    if root.has_error() || root.descendant_count() > MAX_NODES {
        return Some(DYNAMIC);
    }
    let mut analyzer = Analyzer {
        source: command,
        commands: 0,
        depth,
        strict_commands: 0,
        last_substitution_strict: false,
        last_substitution_unbound: false,
        unsafe_dynamic: 0,
        pipeline_input_unguarded: false,
    };
    let mut bindings = Bindings::default();
    analyzer.visit(root, &mut bindings)
}

/// 同一条命令内由字面量绑定的变量：变量名 → 字面量值。
/// `wildcard_vars` 记录来自非敏感通配列表（如 `for d in src/*/`）的循环变量：
/// 这类变量的值可能是任意匹配项，但不是敏感文件名。
#[derive(Default, Clone)]
struct Bindings {
    literal: HashMap<String, String>,
    wildcard_vars: HashSet<String>,
}

struct Analyzer<'a> {
    source: &'a str,
    commands: usize,
    depth: usize,
    /// 进入过的严格命令数量：命令替换用它判断内部是否全是只读命令。
    strict_commands: usize,
    /// 最近一次 visit_substitution 内部是否含写/非只读命令。
    last_substitution_strict: bool,
    /// 最近一次 visit_substitution 内部是否含未绑定变量。
    last_substitution_unbound: bool,
    /// 当前命令里无法静态限定的动态展开数量（未绑定变量、非只读命令替换）。
    /// 用于判断「能否为这条命令保存窄授权」：为 0 时同一条命令的重复执行
    /// 行为是确定的，可以按完全相同的命令保存授权。
    unsafe_dynamic: usize,
    /// 管道上一段是否是「没有安全过滤器的 `find`/`fd`」：紧随其后的 `xargs`
    /// 收到的是任意文件名（含 `.env`），只读目标也不能直接放行。
    pipeline_input_unguarded: bool,
}

impl<'a> Analyzer<'a> {
    fn text(&self, node: tree_sitter::Node) -> &'a str {
        let source: &'a str = self.source;
        source.get(node.byte_range()).unwrap_or("")
    }

    fn visit(&mut self, node: tree_sitter::Node, bindings: &mut Bindings) -> Option<&'static str> {
        match node.kind() {
            "command" => self.visit_command(node, bindings),
            "variable_assignment" => self.visit_assignment(node, bindings, true),
            "declaration_command" => self.visit_declaration(node, bindings),
            "for_statement" => self.visit_for(node, bindings),
            "command_substitution" | "process_substitution" => {
                // 会执行代码的展开：内部命中具体类别就返回它，否则动态。
                // 纯输出/只读命令的参数路径由 check_arg 按策略调用 visit_substitution。
                self.visit_substitution(node, bindings, false)
            }
            "subshell" => {
                // 子 shell 的赋值不外泄到外层。
                let mut inner = bindings.clone();
                self.visit_children(node, &mut inner)
            }
            "redirected_statement" => self.visit_redirected_statement(node, bindings),
            "pipeline" => self.visit_pipeline(node, bindings),
            "test_command" => self.visit_test_command(node, bindings),
            "heredoc_redirect" => self.visit_heredoc(node, bindings),
            "file_redirect" => self.visit_file_redirect(node, bindings, ArgPolicy::Strict),
            "herestring_redirect" => self.visit_herestring(node, bindings),
            _ => self.visit_children(node, bindings),
        }
    }

    /// `cmd args > out 2>&1`：主体命令按普通子命令检查，重定向目标按路径检查。
    /// 纯输出命令（echo/printf/...）的写文件目标出现未绑定变量不要求确认；
    /// 解释器 + heredoc（`bash <<EOF ... EOF`）把 heredoc 当脚本递归解析。
    fn visit_redirected_statement(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        let body = node.child_by_field_name("body");
        let mut interpreter = false;
        if let Some(body) = body {
            if let Some(cmd) = first_command(body) {
                if let Some(name) = command_base_name(cmd, self.source) {
                    interpreter = SHELL_INTERPRETERS.contains(&name.as_str());
                }
            }
            if let Some(hit) = self.visit(body, bindings) {
                return Some(hit);
            }
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for (index, child) in children.iter().enumerate() {
            if node.field_name_for_child(index as u32) != Some("redirect") {
                continue;
            }
            match child.kind() {
                "file_redirect" => {
                    if let Some(hit) = self.visit_file_redirect(*child, bindings, ArgPolicy::Strict)
                    {
                        return Some(hit);
                    }
                }
                "herestring_redirect" => {
                    if let Some(hit) = self.visit_herestring(*child, bindings) {
                        return Some(hit);
                    }
                }
                "heredoc_redirect" => {
                    if interpreter {
                        if let Some(text) = self.heredoc_body_text(*child) {
                            if let Some(hit) = command_hit_depth(text, self.depth + 1) {
                                return Some(hit);
                            }
                        }
                    } else if let Some(hit) = self.visit_heredoc(*child, bindings) {
                        return Some(hit);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// `a | b | c`：各段独立检查。`xargs` 段需要知道「管道上游」是否出现了没有
    /// 安全过滤器的 `find`/`fd`（`find . | xargs cat` 的 `cat` 会读到任意文件），
    /// 所以逐段记录；标记会沿管道向后传递（`find . | head | xargs cat` 仍命中）。
    fn visit_pipeline(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        let mut pending = self.pipeline_input_unguarded;
        for child in children {
            if !child.is_named() {
                continue;
            }
            let before = self.pipeline_input_unguarded;
            self.pipeline_input_unguarded = pending;
            let hit = self.visit(child, bindings);
            if let Some(hit) = hit {
                return Some(hit);
            }
            // 标记沿管道向后传递：`find . | head | xargs cat` 的 head 仍在传递
            // 文件名，不能因为中间多了一段就放行（失败关闭）。
            pending = pending || self.pipeline_output_unguarded(child);
            // 恢复进入管道前的状态，避免把管道内部的标记泄漏到外层。
            self.pipeline_input_unguarded = before;
        }
        None
    }

    /// 管道某一段的输出是否是「没有安全过滤器的 `find`/`fd` 列出的任意文件名」。
    /// 只认字面量命令名（含包装命令剥离）；其它来源（`ls`、`cat`、变量命令等）
    /// 一律视为未标记。
    fn pipeline_output_unguarded(&self, node: tree_sitter::Node) -> bool {
        let mut current = node;
        loop {
            match current.kind() {
                "redirected_statement" => match current.child_by_field_name("body") {
                    Some(body) => current = body,
                    None => return false,
                },
                "pipeline" => {
                    let mut cursor = current.walk();
                    match current.named_children(&mut cursor).last() {
                        Some(child) => current = child,
                        None => return false,
                    }
                }
                "command" => break,
                _ => return false,
            }
        }
        let mut args: Vec<tree_sitter::Node> = Vec::new();
        let mut cursor = current.walk();
        let children: Vec<_> = current.children(&mut cursor).collect();
        for (index, child) in children.iter().enumerate() {
            if current.field_name_for_child(index as u32) == Some("argument") {
                args.push(*child);
            }
        }
        let Some(name) = command_base_name(current, self.source) else {
            return false;
        };
        let (unwrapped, rest) = self.unwrap_wrappers(&name, args);
        let base = unwrapped.rsplit(['/', '\\']).next().unwrap_or(&unwrapped);
        if !matches!(base, "find" | "fd") {
            return false;
        }
        !self.find_has_safe_filter(base == "fd", &rest)
    }

    /// xargs 的解释器目标（`xargs sh -c '<字符串>'`）：找到 `-c` 后的字符串，
    /// 字面量递归解析；字符串含展开返回 `Some(DYNAMIC)`，没有 `-c` 返回 `None`
    /// （由调用方按普通非只读目标处理）。
    fn check_xargs_interpreter(&mut self, tail: &[tree_sitter::Node]) -> Option<&'static str> {
        let mut want = false;
        for arg in tail {
            let text = self.text(*arg);
            if want {
                return match self.literal_text(*arg) {
                    Some(lit) => command_hit_depth(&lit, self.depth + 1),
                    None => Some(DYNAMIC),
                };
            }
            if text == "-c"
                || (text.starts_with('-') && !text.starts_with("--") && text.contains('c'))
            {
                want = true;
            }
        }
        None
    }

    /// `find`/`fd` 是否带「不可能匹配敏感文件名」的安全过滤器，且没有被
    /// `-o`/`-or`/`-not`/`!`/`,` 破坏约束。只看过滤器本身，不关心 exec 段。
    fn find_has_safe_filter(&self, is_fd: bool, args: &[tree_sitter::Node]) -> bool {
        let literal = |index: usize| -> Option<String> {
            args.get(index).and_then(|arg| self.literal_text(*arg))
        };
        let mut has_safe_filter = false;
        let mut filter_unsafe = false;
        let mut index = 0;
        while index < args.len() {
            let Some(text) = literal(index) else {
                index += 1;
                continue;
            };
            match text.as_str() {
                "-o" | "-or" | "-not" | "!" | "," if !is_fd => {
                    filter_unsafe = true;
                    index += 1;
                }
                "-name" | "-iname" | "-path" | "-ipath" | "-lname" | "-ilname" => {
                    match literal(index + 1) {
                        Some(pattern) if glob_pattern_is_safe(&pattern) => {
                            has_safe_filter = true;
                        }
                        _ => filter_unsafe = true,
                    }
                    index += 2;
                }
                "-e" | "--extension" if is_fd => {
                    match literal(index + 1) {
                        Some(ext) if fd_extension_is_safe(&ext) => {
                            has_safe_filter = true;
                        }
                        _ => filter_unsafe = true,
                    }
                    index += 2;
                }
                text if is_fd && text.starts_with("--extension=") => {
                    if fd_extension_is_safe(&text["--extension=".len()..]) {
                        has_safe_filter = true;
                    } else {
                        filter_unsafe = true;
                    }
                    index += 1;
                }
                "-g" | "--glob" if is_fd => {
                    match literal(index + 1) {
                        Some(pattern) if glob_pattern_is_safe(&pattern) => {
                            has_safe_filter = true;
                        }
                        _ => filter_unsafe = true,
                    }
                    index += 2;
                }
                _ => index += 1,
            }
        }
        has_safe_filter && !filter_unsafe
    }

    fn visit_children(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for (index, child) in children.iter().enumerate() {
            if !child.is_named() {
                continue;
            }
            // 条件位置（`if`/`while`/`until` 的 condition）只看字面量，
            // 其中的未绑定变量是分支条件，不是文件访问。
            let is_condition = node.field_name_for_child(index as u32) == Some("condition")
                || (node.kind() == "elif_clause" && index == 1);
            let hit = if is_condition {
                self.visit_lenient(*child, bindings)
            } else {
                self.visit(*child, bindings)
            };
            if let Some(hit) = hit {
                return Some(hit);
            }
        }
        None
    }

    /// 宽松遍历：只查字面量敏感文件名和命令替换，未绑定变量不算命中。
    fn visit_lenient(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            match n.kind() {
                "command_substitution" | "process_substitution" => {
                    let mut inner = bindings.clone();
                    if let Some(hit) = self.visit_children(n, &mut inner) {
                        return Some(hit);
                    }
                    return Some(DYNAMIC);
                }
                "word" | "string" | "raw_string" | "ansi_c_string" | "concatenation" | "number" => {
                    if let Some(lit) = self.literal_text(n) {
                        if let Some(kind) = check_literal_path(&lit) {
                            return Some(kind);
                        }
                    }
                }
                "simple_expansion" | "expansion" | "test_operator" => {}
                _ => {
                    let mut cursor = n.walk();
                    let children: Vec<_> = n.children(&mut cursor).collect();
                    for child in children {
                        if child.is_named() {
                            stack.push(child);
                        }
                    }
                }
            }
        }
        None
    }

    /// `NAME=value`。`strict` 为真（普通赋值语句）时右侧动态按动态命中；
    /// 为假（`export`/`declare` 等声明命令）时右侧只有变量展开不算命中，
    /// 因为声明本身不访问文件。
    fn visit_assignment(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
        strict: bool,
    ) -> Option<&'static str> {
        let name = node
            .child_by_field_name("name")
            .map(|n| variable_name_of(n, self.source).unwrap_or_else(|| self.text(n).to_string()))
            .unwrap_or_default();
        let is_append = node.child(1).map(|c| self.text(c) == "+=").unwrap_or(false);
        let Some(value) = node.child_by_field_name("value") else {
            // `X=`：字面量空值。
            if !is_append {
                bindings.literal.insert(name, String::new());
            }
            return None;
        };
        if value.kind() == "array" {
            let mut cursor = value.walk();
            let items: Vec<_> = value.named_children(&mut cursor).collect();
            let mut first = None;
            for item in items {
                if let Some(lit) = self.literal_text(item) {
                    if let Some(kind) = check_literal_path(&lit) {
                        return Some(kind);
                    }
                    if first.is_none() {
                        first = Some(lit);
                    }
                } else {
                    if let Some(hit) = self.check_arg(item, bindings, ArgPolicy::Strict) {
                        return Some(hit);
                    }
                    return Some(DYNAMIC);
                }
            }
            if let Some(v) = first {
                if !is_append {
                    bindings.literal.insert(name, v);
                }
            }
            return None;
        }
        if let Some(lit) = self.literal_text(value) {
            // 通配符/花括号让右侧取值不确定：按动态处理。
            if has_unescaped_glob(&lit) {
                if !is_append {
                    bindings.literal.remove(&name);
                }
                return Some(DYNAMIC);
            }
            if let Some(kind) = check_literal_path(&lit) {
                return Some(kind);
            }
            if !is_append {
                bindings.literal.insert(name, lit);
            }
            return None;
        }
        // 右侧含展开/替换。
        if let Some(hit) = self.check_arg(value, bindings, ArgPolicy::Strict) {
            if !is_append {
                bindings.literal.remove(&name);
            }
            return Some(hit);
        }
        if !is_append {
            bindings.literal.remove(&name);
        }
        if strict {
            Some(DYNAMIC)
        } else {
            None
        }
    }

    /// 把一个值节点还原成确定的字面量字符串。
    ///
    /// 只有纯字面量（word / string / raw_string / ansi_c_string / number 及
    /// 它们的相邻拼接）才返回 Some；含变量展开、命令替换、算术展开都返回
    /// None。通配符保留在字符串里，由调用方用 `has_unescaped_glob` 判定。
    fn literal_text(&self, node: tree_sitter::Node) -> Option<String> {
        match node.kind() {
            "word" | "string_content" | "number" => Some(unescape_word(self.text(node))),
            "raw_string" => {
                let text = self.text(node);
                Some(
                    text.strip_prefix('\'')
                        .unwrap_or(text)
                        .strip_suffix('\'')
                        .unwrap_or(text)
                        .to_string(),
                )
            }
            "ansi_c_string" => Some(decode_ansi_c(self.text(node))),
            "string" | "concatenation" => {
                let mut out = String::new();
                let mut cursor = node.walk();
                let children: Vec<_> = node.children(&mut cursor).collect();
                for child in children {
                    match child.kind() {
                        "\"" | "'" | "`" | "$" => {}
                        "string_content" => out.push_str(&unescape_double(self.text(child))),
                        "word" => out.push_str(&unescape_word(self.text(child))),
                        "raw_string" | "ansi_c_string" | "string" | "concatenation" | "number" => {
                            out.push_str(&self.literal_text(child)?)
                        }
                        _ => return None,
                    }
                }
                Some(out)
            }
            _ => None,
        }
    }

    fn visit_declaration(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for child in children {
            if child.kind() == "variable_assignment" {
                if let Some(hit) = self.visit_assignment(child, bindings, false) {
                    return Some(hit);
                }
            }
        }
        None
    }

    /// `for f in a b; do ...; done`：列表每项必须是字面量；字面量值查敏感，
    /// 循环变量按字面量绑定（惰性）。
    fn visit_for(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        let var = node
            .child_by_field_name("variable")
            .map(|n| self.text(n).to_string())
            .unwrap_or_default();
        let mut values = Vec::new();
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for (index, child) in children.iter().enumerate() {
            if node.field_name_for_child(index as u32) == Some("value") {
                values.push(*child);
            }
        }
        let body = node.child_by_field_name("body");
        if values.is_empty() {
            // `for f; do` 等价于 `in "$@"`，列表是动态的。
            if !var.is_empty() {
                bindings.literal.remove(&var);
            }
            if let Some(body) = body {
                if let Some(hit) = self.visit(body, bindings) {
                    return Some(hit);
                }
            }
            return Some(DYNAMIC);
        }
        let mut literals = Vec::new();
        let mut list_dynamic = false;
        let mut list_safe_wildcard = false;
        for value in &values {
            if let Some(lit) = self.literal_text(*value) {
                if has_unescaped_glob(&lit) {
                    // 目录通配（`src/*/`）与不可能匹配敏感文件名的通配（`*.rs`）
                    // 只产生「非敏感」的循环变量；可能匹配 `.env`/`*.pem` 等的
                    // 通配（`*`、`*.env`）仍按动态列表处理。
                    if glob_list_is_safe(&lit) {
                        list_safe_wildcard = true;
                    } else {
                        list_dynamic = true;
                    }
                    continue;
                }
                if let Some(kind) = check_literal_path(&lit) {
                    return Some(kind);
                }
                literals.push(lit);
            } else {
                if let Some(hit) = self.check_arg(*value, bindings, ArgPolicy::Strict) {
                    return Some(hit);
                }
                list_dynamic = true;
            }
        }
        if !var.is_empty() {
            if list_dynamic {
                bindings.literal.remove(&var);
                bindings.wildcard_vars.remove(&var);
            } else if list_safe_wildcard {
                bindings.literal.remove(&var);
                bindings.wildcard_vars.insert(var);
            } else {
                bindings.wildcard_vars.remove(&var);
                let first = literals.first().cloned().unwrap_or_default();
                bindings.literal.insert(var, first);
            }
        }
        if let Some(body) = body {
            if let Some(hit) = self.visit(body, bindings) {
                return Some(hit);
            }
        }
        if list_dynamic {
            // 可能匹配敏感文件名的动态列表（`*.env`、`*`）：不能按完全相同
            // 命令保存授权。
            self.unsafe_dynamic += 1;
            return Some(DYNAMIC);
        }
        None
    }

    /// 处理一条 simple command：重定向 → 命令名 → 参数 → 嵌套命令。
    fn visit_command(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        self.commands += 1;
        if self.commands > MAX_COMMANDS {
            return Some(DYNAMIC);
        }
        let mut command_bindings = bindings.clone();
        let mut args: Vec<tree_sitter::Node> = Vec::new();
        let mut redirects: Vec<tree_sitter::Node> = Vec::new();
        let mut name_node = None;
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for (index, child) in children.iter().enumerate() {
            match node.field_name_for_child(index as u32) {
                Some("name") => name_node = Some(*child),
                Some("argument") => args.push(*child),
                Some("redirect") => redirects.push(*child),
                _ => {
                    if child.kind() == "variable_assignment" {
                        if let Some(hit) =
                            self.visit_assignment(*child, &mut command_bindings, true)
                        {
                            return Some(hit);
                        }
                    } else if matches!(
                        child.kind(),
                        "file_redirect" | "herestring_redirect" | "heredoc_redirect"
                    ) {
                        redirects.push(*child);
                    } else if child.is_named() && child.kind() != "command_name" {
                        args.push(*child);
                    }
                }
            }
        }

        // 命令名：字面量直接用；展开/替换走动态判定。
        let name = name_node?;
        let cmd_name = match self.command_name_literal(name) {
            Some(lit) => {
                if let Some(kind) = check_literal_path(&lit) {
                    return Some(kind);
                }
                lit
            }
            None => {
                let mut var = None;
                let mut cursor = name.walk();
                let name_children: Vec<_> = name.named_children(&mut cursor).collect();
                for child in name_children {
                    match child.kind() {
                        "simple_expansion" | "expansion" => {
                            var = variable_name_of(child, self.source);
                        }
                        "command_substitution" | "process_substitution" => {
                            let mut inner = command_bindings.clone();
                            if let Some(hit) = self.visit_children(child, &mut inner) {
                                return Some(hit);
                            }
                            self.unsafe_dynamic += 1;
                            return Some(DYNAMIC);
                        }
                        _ => {
                            self.unsafe_dynamic += 1;
                            return Some(DYNAMIC);
                        }
                    }
                }
                match var.and_then(|v| command_bindings.literal.get(&v).cloned()) {
                    Some(value) => value,
                    None => {
                        self.unsafe_dynamic += 1;
                        return Some(DYNAMIC);
                    }
                }
            }
        };
        let (cmd_name, args) = self.unwrap_wrappers(&cmd_name, args);
        let base = cmd_name.rsplit(['/', '\\']).next().unwrap_or(&cmd_name);
        let policy = ArgPolicy::for_command(base);
        if policy == ArgPolicy::Strict {
            self.strict_commands += 1;
        }
        let is_interpreter = SHELL_INTERPRETERS.contains(&base);

        // 重定向目标。
        for redirect in &redirects {
            match redirect.kind() {
                "file_redirect" => {
                    if let Some(hit) =
                        self.visit_file_redirect(*redirect, &command_bindings, policy)
                    {
                        return Some(hit);
                    }
                }
                "herestring_redirect" => {
                    if let Some(hit) = self.visit_herestring(*redirect, &command_bindings) {
                        return Some(hit);
                    }
                }
                "heredoc_redirect" => {
                    if is_interpreter {
                        // `bash <<EOF ... EOF`：heredoc 是脚本，递归解析。
                        if let Some(text) = self.heredoc_body_text(*redirect) {
                            if let Some(hit) = command_hit_depth(text, self.depth + 1) {
                                return Some(hit);
                            }
                        }
                    } else if let Some(hit) = self.visit_heredoc(*redirect, &command_bindings) {
                        return Some(hit);
                    }
                }
                _ => {}
            }
        }

        // find / fd：写动作与 exec 目标单独检查。
        if policy == ArgPolicy::ReadOnlyFind {
            if let Some(hit) = self.check_find_actions(base == "fd", &args, &command_bindings) {
                return Some(hit);
            }
        }

        // xargs：按其后的目标命令判定（`find . | xargs cat` 这类管道）。
        if base == "xargs" {
            return self.check_xargs(&args, &command_bindings);
        }

        // 参数：字面量一律查敏感；含展开的按命令类别判定。
        let mut literal_args: Vec<String> = Vec::new();
        let mut all_literal = true;
        for arg in &args {
            if let Some(lit) = self.literal_text(*arg) {
                if let Some(kind) = check_literal_path(&lit) {
                    return Some(kind);
                }
                literal_args.push(lit);
            } else {
                all_literal = false;
                if let Some(hit) = self.check_arg(*arg, &command_bindings, policy) {
                    return Some(hit);
                }
            }
        }

        // 嵌套命令字符串。
        if base == "eval" {
            if args.is_empty() {
                return None;
            }
            if all_literal {
                let joined = literal_args.join(" ");
                return command_hit_depth(&joined, self.depth + 1);
            }
            return Some(DYNAMIC);
        }
        if is_interpreter {
            let mut want = false;
            for arg in &args {
                let text = self.text(*arg);
                if want {
                    return match self.literal_text(*arg) {
                        Some(lit) => command_hit_depth(&lit, self.depth + 1),
                        None => Some(DYNAMIC),
                    };
                }
                if text == "-c"
                    || (text.starts_with('-') && !text.starts_with("--") && text.contains('c'))
                {
                    want = true;
                }
            }
            return None;
        }
        if base == "trap" {
            if let Some(first) = args.first() {
                return match self.literal_text(*first) {
                    Some(lit) if !matches!(lit.as_str(), "-" | "l" | "p") => {
                        command_hit_depth(&lit, self.depth + 1)
                    }
                    Some(_) => None,
                    None => Some(DYNAMIC),
                };
            }
        }
        None
    }

    fn command_name_literal(&self, node: tree_sitter::Node) -> Option<String> {
        let mut out = String::new();
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        if children.is_empty() {
            return self.literal_text(node);
        }
        for child in children {
            out.push_str(&self.literal_text(child)?);
        }
        Some(out)
    }

    /// 剥离 `sudo` / `env` / `timeout` 等包装，返回实际命令名和剩余参数。
    fn unwrap_wrappers<'n>(
        &self,
        cmd_name: &str,
        mut args: Vec<tree_sitter::Node<'n>>,
    ) -> (String, Vec<tree_sitter::Node<'n>>) {
        let mut current = cmd_name.to_string();
        loop {
            let base = current
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&current)
                .to_string();
            if !WRAPPER_COMMANDS.contains(&base.as_str()) {
                return (current, args);
            }
            let mut index = 0;
            let mut found = None;
            let mut timeout_skipped = false;
            while index < args.len() {
                let Some(lit) = self.literal_text(args[index]) else {
                    break;
                };
                if lit == "--" {
                    index += 1;
                    continue;
                }
                if lit.starts_with('-') && lit.len() > 1 {
                    let takes_value = match base.as_str() {
                        "sudo" | "doas" => matches!(
                            lit.as_str(),
                            "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-U"
                        ),
                        "env" => matches!(lit.as_str(), "-u" | "-C" | "-S"),
                        "timeout" => matches!(lit.as_str(), "-s" | "-k"),
                        _ => false,
                    };
                    index += 1;
                    if takes_value && index < args.len() {
                        index += 1;
                    }
                    continue;
                }
                if base == "env" && lit.contains('=') {
                    index += 1;
                    continue;
                }
                if base == "timeout" && !timeout_skipped {
                    timeout_skipped = true;
                    index += 1;
                    continue;
                }
                found = Some((lit, index));
                break;
            }
            match found {
                Some((new_name, index)) => {
                    current = new_name;
                    args = args[index + 1..].to_vec();
                }
                None => return (current, args),
            }
        }
    }

    /// 检查一个含展开的参数值。
    ///
    /// - 命令替换 / 进程替换：递归内部（命中具体类别就返回）；
    ///   纯输出命令里的命令替换，内部全部是只读/纯输出命令时不算命中；
    /// - 未绑定变量：按命令策略（纯输出/元数据/循环变量）判定；
    /// - 拼接里的字面量片段（`$d/.env` 的 `.env`）仍查敏感文件名。
    fn check_arg(
        &mut self,
        node: tree_sitter::Node,
        bindings: &Bindings,
        policy: ArgPolicy,
    ) -> Option<&'static str> {
        let mut unbound = false;
        let mut subst: Vec<tree_sitter::Node> = Vec::new();
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            match n.kind() {
                "command_substitution" | "process_substitution" => subst.push(n),
                "simple_expansion" | "expansion" => {
                    match variable_name_of(n, self.source) {
                        Some(name) if bindings.literal.contains_key(&name) => {}
                        Some(name) if bindings.wildcard_vars.contains(&name) => {
                            if !policy.allows_loop_var() {
                                unbound = true;
                            }
                        }
                        _ => unbound = true,
                    }
                    // `${X:-.env}` / `${X:-$(ls)}`：检查展开内部的字面量默认值
                    // 和命令替换。
                    if n.kind() == "expansion" {
                        let mut cursor = n.walk();
                        let children: Vec<_> = n.named_children(&mut cursor).collect();
                        for child in children {
                            if child.kind() == "variable_name" {
                                continue;
                            }
                            if matches!(
                                child.kind(),
                                "word" | "string" | "raw_string" | "ansi_c_string"
                            ) {
                                if let Some(lit) = self.literal_text(child) {
                                    if let Some(kind) = check_literal_path(&lit) {
                                        return Some(kind);
                                    }
                                }
                            }
                            stack.push(child);
                        }
                    }
                }
                "arithmetic_expansion" | "brace_expression" => {}
                "word" | "string_content" | "raw_string" | "ansi_c_string" => {
                    // 拼接片段里的字面量（如 `$d/.env` 的 `.env`）仍然检查。
                    if let Some(lit) = self.literal_text(n) {
                        if let Some(kind) = check_literal_path(&lit) {
                            return Some(kind);
                        }
                    }
                }
                "number" => {}
                _ => {
                    let mut cursor = n.walk();
                    let children: Vec<_> = n.children(&mut cursor).collect();
                    for child in children {
                        if child.is_named() {
                            stack.push(child);
                        }
                    }
                }
            }
        }
        if !subst.is_empty() {
            let allow_readonly = policy.allows_substitution();
            for node in subst {
                if let Some(hit) = self.visit_substitution(node, bindings, allow_readonly) {
                    return Some(hit);
                }
            }
            if !allow_readonly {
                return Some(DYNAMIC);
            }
        }
        if unbound && !policy.allows_unbound() {
            self.unsafe_dynamic += 1;
            return Some(DYNAMIC);
        }
        None
    }

    /// 进入一次命令替换 / 进程替换：内部命中具体类别就返回；
    /// `allow_readonly` 为真时，内部没有写命令（全部是只读/纯输出命令）则不命中。
    fn visit_substitution(
        &mut self,
        node: tree_sitter::Node,
        bindings: &Bindings,
        allow_readonly: bool,
    ) -> Option<&'static str> {
        let mut inner = bindings.clone();
        let before = self.strict_commands;
        let hit = self.visit_children(node, &mut inner);
        let strict_inside = self.strict_commands.saturating_sub(before);
        let unbound = contains_unbound_expansion(node, bindings, self.source);
        self.last_substitution_strict = strict_inside > 0;
        self.last_substitution_unbound = unbound;
        if let Some(hit) = hit {
            return Some(hit);
        }
        if allow_readonly && strict_inside == 0 {
            return None;
        }
        // 命令替换内部含写/非只读命令或未绑定变量：不能按「完全相同的命令」
        // 保存授权（`echo $(rm -rf x)`、`cat $(echo $FILE)`）。
        if strict_inside > 0 || unbound {
            self.unsafe_dynamic += 1;
        }
        Some(DYNAMIC)
    }

    /// `find` / `fd` 的写动作与 `-exec` 目标检查。
    ///
    /// 规则（失败关闭，宁可多问一次）：
    /// - `-delete` / `-fprint*` / `-fls` / `-ok*` 等写动作：动态命中（不可保存）；
    /// - exec 段内的参数：字面量敏感路径（`-exec cat .env \;`）返回具体类别；
    ///   含未绑定变量 / 命令替换的参数按动态命中（`-exec grep $PAT {} \;`）；
    /// - exec 目标必须是只读命令（`READ_ONLY_EXEC_TARGETS`），且必须是字面量
    ///   （`-exec $CMD {} \;` 无法静态判断，动态命中）；
    /// - exec 必须被「不可能匹配敏感文件名」的过滤器约束：
    ///   * `find`：安全 `-name`/`-iname`/`-path`/`-ipath`/`-lname`/`-ilname`
    ///     必须出现在该 exec 之前，且之前不得出现 `-o`/`-or`/`!`/`-not`/`,`；
    ///   * `fd`：安全 `-e`/`--extension`/`-g`/`--glob` 必须出现在 exec 之前
    ///     （exec 会消费其后的全部参数，`-x` 之后的 `-e` 是目标命令的参数）；
    ///   * 不安全的过滤器通配（`*`、`*.env`、`-e pem` 等）让 exec 动态命中。
    ///
    /// 因此 `find . -exec cat {} +`、`find . -execdir cat {} +`、
    /// `find . -exec cat {} \; -name '*.rs'`、`fd -x cat {}`、
    /// `fd --exec-batch cat {}` 命中；`find . -name '*.rs' -exec cat {} +`、
    /// `fd -e rs -x cat {}` 放行。
    fn check_find_actions(
        &mut self,
        is_fd: bool,
        args: &[tree_sitter::Node],
        bindings: &Bindings,
    ) -> Option<&'static str> {
        let mut texts: Vec<Option<String>> = Vec::with_capacity(args.len());
        for arg in args {
            texts.push(self.literal_text(*arg));
        }
        let literal =
            |index: usize| -> Option<&str> { texts.get(index).and_then(|value| value.as_deref()) };

        // 第一遍：整条命令（含 exec 段内部）的字面量敏感路径返回具体类别，
        // 让 `find . -exec cat .env \\;` 归为直接敏感命中而不是泛泛的动态命中。
        for text in texts.iter().flatten() {
            if let Some(kind) = check_literal_path(text) {
                return Some(kind);
            }
        }

        let mut has_safe_filter = false;
        let mut filter_unsafe = false;
        let mut exec_seen = false;
        let mut exec_unguarded = false;
        let mut index = 0;
        while index < texts.len() {
            let Some(text) = literal(index) else {
                index += 1;
                continue;
            };
            match text {
                "-delete" | "-fls" | "-fprint" | "-fprint0" | "-fprintf" | "-ok" | "-okdir" => {
                    // 写动作（删除/写文件）：不能按完全相同的命令保存授权。
                    self.unsafe_dynamic += 1;
                    return Some(DYNAMIC);
                }
                // 逻辑组合：`-name '*.rs' -o -exec cat {} \\;` 的 exec 会作用到
                // 不匹配过滤器的文件上；`! -name ...` 同理。保守视为过滤器失效。
                "-o" | "-or" | "-not" | "!" | "," if !is_fd => {
                    filter_unsafe = true;
                    index += 1;
                }
                "-name" | "-iname" | "-path" | "-ipath" | "-lname" | "-ilname" => {
                    match literal(index + 1) {
                        Some(pattern) if glob_pattern_is_safe(pattern) => {
                            has_safe_filter = true;
                        }
                        _ => filter_unsafe = true,
                    }
                    index += 2;
                }
                "-e" | "--extension" if is_fd => {
                    match literal(index + 1) {
                        Some(ext) if fd_extension_is_safe(ext) => {
                            has_safe_filter = true;
                        }
                        _ => filter_unsafe = true,
                    }
                    index += 2;
                }
                // `--extension=rs` 的 `=` 写法。
                text if is_fd && text.starts_with("--extension=") => {
                    if fd_extension_is_safe(&text["--extension=".len()..]) {
                        has_safe_filter = true;
                    } else {
                        filter_unsafe = true;
                    }
                    index += 1;
                }
                "-g" | "--glob" if is_fd => {
                    if literal(index + 1).is_some_and(glob_pattern_is_safe) {
                        has_safe_filter = true;
                    } else {
                        filter_unsafe = true;
                    }
                    index += 2;
                }
                "-exec" | "-execdir" | "-x" | "-X" | "--exec" | "--exec-batch" => {
                    let is_find_exec = matches!(text, "-exec" | "-execdir");
                    // 非 fd 命令一律按 find 规则从严（含未知的 `-x` 变体）。
                    let strict_find = !is_fd || is_find_exec;
                    exec_seen = true;
                    if strict_find && (!has_safe_filter || filter_unsafe) {
                        // find 的 exec 在过滤器之前（`find . -exec cat {} \\; -name '*.rs'`）：
                        // exec 已作用于全部文件，后面的过滤器约束不了它。
                        exec_unguarded = true;
                    }
                    let Some(target) = literal(index + 1) else {
                        // 目标含展开（`-exec $CMD {} \\;`）：无法静态判断。
                        self.unsafe_dynamic += 1;
                        return Some(DYNAMIC);
                    };
                    let target = target.rsplit(['/', '\\']).next().unwrap_or(target);
                    if !READ_ONLY_EXEC_TARGETS.contains(&target) {
                        // exec 目标是写/非只读命令（`find . -exec rm {} +`、`fd -X rm {}`）：
                        // 可能作用于任意文件（含 `.env`），不可保存授权。
                        self.unsafe_dynamic += 1;
                        return Some(DYNAMIC);
                    }
                    // exec 段：检查参数里的动态展开，直到 `;` / `+` 结束
                    // （fd 省略 `;` 时到参数结尾）。exec 段内的 `-e`/`-g` 是
                    // 目标命令自己的参数，不能当过滤器（`fd -x grep -e foo {}`）。
                    index += 2;
                    while index < texts.len() {
                        match literal(index) {
                            Some(";") | Some("+") => break,
                            Some(_) => index += 1,
                            None => {
                                // 非字面量参数：未绑定变量 / 命令替换按动态命中。
                                if let Some(hit) = self.check_arg(
                                    args[index],
                                    bindings,
                                    ArgPolicy::ReadOnlyContent,
                                ) {
                                    return Some(hit);
                                }
                                index += 1;
                            }
                        }
                    }
                }
                _ => index += 1,
            }
        }
        if exec_seen {
            // find 的 exec 在出现时已按「之前的过滤器」判定（exec_unguarded）；
            // fd 的 `-e`/`-g` 是 OR 组合且只能出现在 exec 之前，按整条命令判定。
            let unguarded = exec_unguarded || (is_fd && (!has_safe_filter || filter_unsafe));
            if unguarded {
                // 没有安全过滤器的 exec（`find . -exec cat {} +`、`fd -x cat {}`）：
                // 可能读到任意文件（含 `.env`），不可保存授权。
                self.unsafe_dynamic += 1;
                return Some(DYNAMIC);
            }
        }
        None
    }

    /// `xargs` 的目标命令判定（失败关闭，宁可多问一次）。
    ///
    /// 规则：
    /// - 先扫一遍全部字面量参数（含目标之后的参数）：字面量敏感路径返回具体
    ///   类别（`xargs cat .env`、`xargs -a .env cat`、`xargs sh -c 'cat .env'`）；
    /// - 跳过 xargs 自己的选项（`-0`/`--null`、`-r`、`-n N`、`-P N`、`-I R`、
    ///   `-L N`、`-d C`、`-E EOF`、`-a FILE`、`-t`、`-p`、`--` 等，只跳不解释语义），
    ///   之后第一个非选项参数是目标命令名；
    /// - 没有目标命令（`find . | xargs`、`xargs -0`）或目标命令含展开（`xargs $CMD`、
    ///   `xargs $(echo cat)`）：动态命中且不可保存；
    /// - 目标是纯输出命令（`echo`/`printf`/...）：放行；
    /// - 目标是只读命令（`READ_ONLY_EXEC_TARGETS`）：放行；但管道上一段是没有
    ///   安全过滤器的 `find`/`fd`（`find . | xargs cat`）时，目标会读到任意
    ///   文件名（含 `.env`），按动态命中且不可保存；
    /// - 目标是其它命令（`rm`/`mv`/`chmod`/`sh`/`python`/`find`...）：动态命中
    ///   且不可保存；
    /// - 目标之后的参数按只读内容策略检查（`xargs cat $FILE` 动态命中；
    ///   `xargs cat` 的 `{}` 占位符是 xargs 语义，不触发）；
    /// - xargs 自身选项里的动态展开按动态命中且不可保存。
    ///   解释器目标（`sh -c '...'`）不在只读清单里，直接按动态命中；其中的
    ///   字面量敏感路径（`xargs sh -c 'cat .env'`）由第一遍返回具体类别。
    fn check_xargs(
        &mut self,
        args: &[tree_sitter::Node],
        bindings: &Bindings,
    ) -> Option<&'static str> {
        let upstream_unguarded = std::mem::take(&mut self.pipeline_input_unguarded);
        let mut texts: Vec<Option<String>> = Vec::with_capacity(args.len());
        for arg in args {
            texts.push(self.literal_text(*arg));
        }
        let literal =
            |index: usize| -> Option<&str> { texts.get(index).and_then(|value| value.as_deref()) };

        // 第一遍：整条命令的字面量参数（含目标之后的参数）查敏感文件名，
        // `xargs cat .env` / `xargs -a .env cat` / `xargs sh -c 'cat .env'`
        // 归为直接敏感命中而不是泛泛的动态命中。
        for text in texts.iter().flatten() {
            if let Some(kind) = check_literal_path(text) {
                return Some(kind);
            }
            // `-a.env` / `-I.env` 这类短选项紧贴取值的写法：取值也是被访问的路径。
            if let Some(value) = xargs_short_option_value(text) {
                if let Some(kind) = check_literal_path(value) {
                    return Some(kind);
                }
            }
        }

        // 定位目标命令：跳过 xargs 选项，并标记选项里的动态展开。
        let mut index = 0;
        let mut options_dynamic = false;
        while index < texts.len() {
            let Some(text) = literal(index) else {
                // 选项位置出现未绑定变量 / 命令替换（`xargs $CMD`、`xargs $(echo cat)`）：
                // 目标命令无法静态判断，不可保存授权。
                if let Some(hit) = self.check_arg(args[index], bindings, ArgPolicy::Strict) {
                    if hit == DYNAMIC {
                        self.unsafe_dynamic += 1;
                    }
                    return Some(hit);
                }
                self.unsafe_dynamic += 1;
                return Some(DYNAMIC);
            };
            if text == "--" {
                index += 1;
                break;
            }
            if text.starts_with('-') && text.len() > 1 {
                let takes_value = xargs_option_takes_value(text);
                index += 1;
                if takes_value && index < texts.len() {
                    if texts[index].is_none() {
                        // `-a $FILE` / `-I $TAG` 等：取值含展开，按动态命中。
                        options_dynamic = true;
                        if let Some(hit) =
                            self.check_arg(args[index], bindings, ArgPolicy::ReadOnlyContent)
                        {
                            if hit == DYNAMIC {
                                self.unsafe_dynamic += 1;
                            }
                            return Some(hit);
                        }
                    }
                    index += 1;
                }
                continue;
            }
            break;
        }

        if options_dynamic {
            self.unsafe_dynamic += 1;
            return Some(DYNAMIC);
        }

        // 没有目标命令（`find . | xargs`、`xargs -0`）：默认目标不确定。
        let Some(target) = texts.get(index).and_then(|value| value.as_deref()) else {
            self.unsafe_dynamic += 1;
            return Some(DYNAMIC);
        };
        let target_base = target.rsplit(['/', '\\']).next().unwrap_or(target);
        if PURE_OUTPUT_COMMANDS.contains(&target_base) {
            return None;
        }
        if !READ_ONLY_EXEC_TARGETS.contains(&target_base) {
            // 解释器目标：`xargs sh -c 'cat .env'` 的 `-c` 字符串递归解析，
            // 内部命中具体类别就返回它（`Some(".env")`）；字符串含展开或无法
            // 静态解析时动态命中且不可保存。
            if SHELL_INTERPRETERS.contains(&target_base) {
                if let Some(hit) = self.check_xargs_interpreter(&args[index + 1..]) {
                    if hit == DYNAMIC {
                        self.unsafe_dynamic += 1;
                    }
                    return Some(hit);
                }
            }
            // 目标是写/非只读命令（`ls | xargs rm`、`find . | xargs sh -c '...'`）：
            // 可能作用于任意文件（含 `.env`），不可保存授权。
            self.unsafe_dynamic += 1;
            return Some(DYNAMIC);
        }

        // 目标之后的参数：字面量已在第一遍查过，这里只查动态展开
        // （`xargs cat $FILE`、`xargs grep $(echo x)`）。`{}` 是 xargs 占位符，
        // 不是文件路径，字面量查不出东西，自然不触发。
        for arg in &args[index + 1..] {
            if self.literal_text(*arg).is_none() {
                if let Some(hit) = self.check_arg(*arg, bindings, ArgPolicy::ReadOnlyContent) {
                    if hit == DYNAMIC && upstream_unguarded {
                        // 来源是无过滤器的 find/fd：命令替换即使确定性也不可保存。
                        self.unsafe_dynamic += 1;
                    }
                    return Some(hit);
                }
            }
        }
        if upstream_unguarded {
            // 管道上一段是没有安全过滤器的 `find`/`fd`：`cat` 会读到列出的任意
            // 文件名（含 `.env`），不能按只读放行。
            self.unsafe_dynamic += 1;
            return Some(DYNAMIC);
        }
        None
    }

    fn visit_test_command(
        &mut self,
        node: tree_sitter::Node,
        bindings: &mut Bindings,
    ) -> Option<&'static str> {
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            match n.kind() {
                "word" | "string" | "raw_string" | "ansi_c_string" | "concatenation" => {
                    if let Some(lit) = self.literal_text(n) {
                        if let Some(kind) = check_literal_path(&lit) {
                            return Some(kind);
                        }
                    } else if let Some(hit) = self.check_arg(n, bindings, ArgPolicy::Strict) {
                        return Some(hit);
                    }
                }
                "simple_expansion"
                | "expansion"
                | "command_substitution"
                | "process_substitution" => {
                    if let Some(hit) = self.check_arg(n, bindings, ArgPolicy::Strict) {
                        return Some(hit);
                    }
                }
                "test_command"
                | "unary_expression"
                | "binary_expression"
                | "parenthesized_expression"
                | "negated_command"
                | "ternary_expression" => {
                    let mut cursor = n.walk();
                    let children: Vec<_> = n.children(&mut cursor).collect();
                    for child in children {
                        if child.is_named() {
                            stack.push(child);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn visit_file_redirect(
        &mut self,
        node: tree_sitter::Node,
        bindings: &Bindings,
        _policy: ArgPolicy,
    ) -> Option<&'static str> {
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for (index, child) in children.iter().enumerate() {
            if node.field_name_for_child(index as u32) != Some("destination") {
                continue;
            }
            let text = self.text(*child);
            // `2>&1` / `>&-`：数字或 `-` 是文件描述符，不是路径。
            if text.chars().all(|c| c.is_ascii_digit()) || text == "-" {
                continue;
            }
            if let Some(lit) = self.literal_text(*child) {
                if let Some(kind) = check_literal_path(&lit) {
                    return Some(kind);
                }
                continue;
            }
            // 目标含展开：动态。重定向目标就是被访问的路径，无论命令是什么。
            if let Some(hit) = self.check_arg(*child, bindings, ArgPolicy::Strict) {
                return Some(hit);
            }
            return Some(DYNAMIC);
        }
        None
    }

    fn visit_herestring(
        &mut self,
        node: tree_sitter::Node,
        bindings: &Bindings,
    ) -> Option<&'static str> {
        let mut cursor = node.walk();
        let children: Vec<_> = node.children(&mut cursor).collect();
        for child in children {
            if child.is_named() && child.kind() != "file_descriptor" {
                if let Some(lit) = self.literal_text(child) {
                    if let Some(kind) = check_literal_path(&lit) {
                        return Some(kind);
                    }
                } else if let Some(hit) = self.check_arg(child, bindings, ArgPolicy::Strict) {
                    return Some(hit);
                }
            }
        }
        None
    }

    fn heredoc_body_text(&self, node: tree_sitter::Node) -> Option<&'a str> {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "heredoc_body" {
                return self.source.get(child.byte_range());
            }
        }
        None
    }

    /// heredoc 内容本身是数据；只检查会执行的命令替换。
    fn visit_heredoc(
        &mut self,
        node: tree_sitter::Node,
        bindings: &Bindings,
    ) -> Option<&'static str> {
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            match n.kind() {
                "command_substitution" | "process_substitution" => {
                    let mut inner = bindings.clone();
                    if let Some(hit) = self.visit_children(n, &mut inner) {
                        return Some(hit);
                    }
                    return Some(DYNAMIC);
                }
                "simple_expansion" | "expansion" | "heredoc_content" | "heredoc_end"
                | "heredoc_start" | "word" => {}
                _ => {
                    let mut cursor = n.walk();
                    let children: Vec<_> = n.children(&mut cursor).collect();
                    for child in children {
                        if child.is_named() {
                            stack.push(child);
                        }
                    }
                }
            }
        }
        None
    }
}

/// 子树里是否存在未绑定的变量展开（`$X` / `${X}` 且不在同命令字面量绑定中）。
/// 用于判断命令替换能否按「完全相同的命令」保存授权。
fn contains_unbound_expansion(node: tree_sitter::Node, bindings: &Bindings, source: &str) -> bool {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "simple_expansion" | "expansion") {
            let bound = variable_name_of(n, source).is_some_and(|name| {
                bindings.literal.contains_key(&name) || bindings.wildcard_vars.contains(&name)
            });
            if !bound {
                return true;
            }
        }
        let mut cursor = n.walk();
        let children: Vec<_> = n.children(&mut cursor).collect();
        for child in children {
            if child.is_named() {
                stack.push(child);
            }
        }
    }
    false
}

/// 在一个语句子树里找第一条 simple command（不进入命令替换等子节点）。
fn first_command<'t>(node: tree_sitter::Node<'t>) -> Option<tree_sitter::Node<'t>> {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "command" {
            return Some(n);
        }
        let mut cursor = n.walk();
        let children: Vec<_> = n.named_children(&mut cursor).collect();
        for child in children {
            if matches!(
                child.kind(),
                "command_substitution" | "process_substitution" | "string" | "raw_string"
            ) {
                continue;
            }
            stack.push(child);
        }
    }
    None
}

/// 命令名的字面量 basename（`/usr/bin/bash` → `bash`）。动态命令名返回 None。
fn command_base_name(command: tree_sitter::Node, source: &str) -> Option<String> {
    let name = command.child_by_field_name("name")?;
    let mut text = String::new();
    let mut cursor = name.walk();
    let children: Vec<_> = name.named_children(&mut cursor).collect();
    if children.is_empty() {
        text.push_str(source.get(name.byte_range()).unwrap_or(""));
    } else {
        for child in children {
            if matches!(
                child.kind(),
                "simple_expansion" | "expansion" | "command_substitution" | "process_substitution"
            ) {
                return None;
            }
            text.push_str(source.get(child.byte_range()).unwrap_or(""));
        }
    }
    let text = text.trim_matches(|c| c == '"' || c == '\'');
    Some(text.rsplit(['/', '\\']).next().unwrap_or(text).to_string())
}

fn has_unescaped_glob(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && !cfg!(windows) {
            let _ = chars.next();
            continue;
        }
        if matches!(c, '*' | '?' | '[' | ']') {
            return true;
        }
    }
    false
}

/// 去掉**尾部**未转义的通配符后做敏感文件名判断（`.env*` 按 `.env`、`id_rsa*`
/// 按 `id_rsa` 处理）。前缀通配符（`*.env`）保留：它匹配的是任意后缀文件，
/// 不等于精确的 `.env`。
fn strip_glob(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && !cfg!(windows) {
            out.push(c);
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if c == '*' {
            continue;
        }
        out.push(c);
    }
    out
}

fn check_literal_path(text: &str) -> Option<&'static str> {
    if let Some(kind) = sensitive_path(&strip_glob(text)) {
        return Some(kind);
    }
    // `--config=.env` / `-f=.env`：选项名与值用 `=` 分隔，值本身是路径。
    if let Some((_, value)) = text.split_once('=') {
        if !value.is_empty() {
            if let Some(kind) = sensitive_path(&strip_glob(value)) {
                return Some(kind);
            }
        }
    }
    None
}

/// 解开词里的反斜杠转义。Windows 上 `\` 是路径分隔符，只对 shell 元字符生效。
fn unescape_word(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek().copied() {
                Some(next)
                    if !cfg!(windows)
                        || matches!(
                            next,
                            ' ' | '\t'
                                | '\n'
                                | '"'
                                | '\''
                                | '$'
                                | '`'
                                | '\\'
                                | ';'
                                | '|'
                                | '&'
                                | '('
                                | ')'
                                | '<'
                                | '>'
                        ) =>
                {
                    chars.next();
                    if next != '\n' {
                        out.push(next);
                    }
                }
                _ => out.push(c),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 双引号内容里的转义：只有 `\" \\ \$ \` \<newline>` 生效。
fn unescape_double(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if matches!(next, '"' | '\\' | '$' | '`' | '\n') {
                    chars.next();
                    if next != '\n' {
                        out.push(next);
                    }
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

fn decode_ansi_c(text: &str) -> String {
    let inner = text
        .trim_start_matches("$'")
        .trim_end_matches('\'')
        .to_string();
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some('\'') => out.push('\''),
                Some('x') => {
                    let mut hex = String::new();
                    while let Some(&d) = chars.peek() {
                        if d.is_ascii_hexdigit() && hex.len() < 2 {
                            hex.push(d);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    if let Ok(v) = u8::from_str_radix(&hex, 16) {
                        out.push(v as char);
                    }
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// xargs 选项是否要吞掉下一个参数作为取值。
///
/// 覆盖 GNU/BSD 的常用写法（`-n N`、`-P N`、`-I R`、`-L N`、`-d C`、`-E EOF`、
/// `-a FILE`、`-s N` 以及对应的 `--max-args=` 等长选项）；`--` 单独处理。
/// 不做精确语义，只保证目标命令名不会被当成取值跳过。
fn xargs_option_takes_value(option: &str) -> bool {
    const SHORT_WITH_VALUE: [&str; 11] = [
        "-n", "-P", "-I", "-L", "-l", "-d", "-E", "-e", "-a", "-s", "-J",
    ];
    if SHORT_WITH_VALUE.contains(&option) {
        return true;
    }
    matches!(
        option,
        "--max-args"
            | "--max-procs"
            | "--replace"
            | "--max-lines"
            | "--max-chars"
            | "--delimiter"
            | "--eof"
            | "--arg-file"
            | "--process-slot-var"
    )
}

/// 短选项紧贴取值的写法（`-a.env`、`-n1`、`-I{}`）：返回选项后的取值文本。
/// 只识别会吞取值的短选项；其它返回 `None`。
fn xargs_short_option_value(text: &str) -> Option<&str> {
    if text.len() <= 2 || !text.starts_with('-') || text.starts_with("--") {
        return None;
    }
    let mut chars = text.char_indices();
    chars.next()?; // '-'
    let (offset, flag) = chars.next()?;
    let flag = format!("-{flag}");
    if matches!(
        flag.as_str(),
        "-n" | "-P" | "-I" | "-L" | "-l" | "-d" | "-E" | "-e" | "-a" | "-s" | "-J"
    ) {
        Some(&text[offset + 1..])
    } else {
        None
    }
}

/// 取 `$X` / `${X}` / `${X[...]}` 的变量名。
fn variable_name_of(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    for child in children {
        match child.kind() {
            "variable_name" | "simple_variable_name" | "special_variable_name" => {
                return source.get(child.byte_range()).map(|s| s.to_string());
            }
            "subscript" => {
                let mut c = child.walk();
                let subs: Vec<_> = child.children(&mut c).collect();
                for sub in subs {
                    if sub.kind() == "variable_name" {
                        return source.get(sub.byte_range()).map(|s| s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    // 兜底：直接从文本取变量名。
    let text = source.get(node.byte_range()).unwrap_or("");
    let name: String = text
        .trim_start_matches('$')
        .trim_start_matches('{')
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// 从工具参数里提取所有「可能是路径」的字符串。
///
/// starcode 工具参数口径：`file_path`（编辑类）、`path`（Grep/Glob/LS/
/// ReadManyFiles pattern 形态）、`notebook_path`（Notebook 系列）、
/// `paths`（字符串数组）。没被列出的键一律不动——宁可少查也不能把
/// `pattern="*.pem"` 这种搜索词误当路径。
///
/// `dir_path` 不在通用清单里：它是 Glob/LS/Bash 的目录参数，语义与 `path`
/// 不同；Grep 的 `dir_path` 别名由 `grep_path_args` 单独处理。
/// `file_paths`（Read 批量形态）也暂不纳入，见任务报告「未做项」。
fn path_args(args: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["file_path", "path", "notebook_path"] {
        if let Some(s) = args.get(key).and_then(|v| v.as_str()) {
            out.push(s.to_string());
        }
    }
    if let Some(arr) = args.get("paths").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// Grep 专属的路径参数：`path` 的别名 `dir_path`（`src/tools/search.rs:628-633`）。
/// 只对 Grep 生效——其它工具（Glob/LS/Bash）的 `dir_path` 语义不同，不套用。
fn grep_path_args(args: &serde_json::Value) -> Vec<String> {
    args.get("dir_path")
        .and_then(|v| v.as_str())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default()
}

/// Grep 的文件过滤模式参数（`include_pattern` 及旧别名、`exclude_pattern`、
/// `file_types`），每个元素是「模式文本」：`file_types` 的扩展名会被转成 `*.<ext>`。
///
/// 与 `src/tools/search.rs::resolve_include_pattern` 的优先级对齐：`include_pattern`
/// 键一旦存在（哪怕不是字符串）就只用它，旧别名 `file_pattern`/`include`/`Glob`/`glob`
/// 不再生效；这样不会因为「执行层没用的别名」制造误报。
fn grep_pattern_args(args: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    let include = match args.get("include_pattern") {
        Some(value) => value.as_str().map(str::to_string),
        None => ["file_pattern", "include", "Glob", "glob"]
            .into_iter()
            .find_map(|key| args.get(key).and_then(|v| v.as_str()).map(str::to_string)),
    };
    if let Some(pattern) = include {
        out.push(pattern);
    }
    if let Some(pattern) = args.get("exclude_pattern").and_then(|v| v.as_str()) {
        out.push(pattern.to_string());
    }
    if let Some(arr) = args.get("file_types").and_then(|v| v.as_array()) {
        for value in arr {
            if let Some(ext) = value.as_str() {
                // 模型可能带前导点（`.env`），统一成 `*.env` 再判。
                let ext = ext.trim().trim_start_matches('.');
                if !ext.is_empty() {
                    out.push(format!("*.{ext}"));
                }
            }
        }
    }
    out
}

/// 通配模式里 globset 也认、但 `has_unescaped_glob` 不认的元字符（`{a,b}` 花括号分支）。
fn pattern_has_glob_meta(basename: &str) -> bool {
    has_unescaped_glob(basename) || basename.contains('{') || basename.contains('}')
}

/// 把 `{a,b}` 花括号分支展开成若干具体模式。
///
/// Grep 的 include/exclude 由 globset 编译，`*.{rs,toml}` 是合法写法；`glob` crate
/// 不认花括号，直接判会漏掉 `{*.env,*.rs}`。展开失败（花括号不配对、嵌套过深、
/// 分支超过 64 个）返回 `None`，调用方按不安全处理（失败关闭）。
fn expand_brace_alternatives(pattern: &str) -> Option<Vec<String>> {
    const MAX_ALTERNATIVES: usize = 64;
    const MAX_PASSES: usize = 8;
    let mut current = vec![pattern.to_string()];
    for _ in 0..MAX_PASSES {
        let mut next = Vec::new();
        let mut any = false;
        for pat in &current {
            let Some(open) = pat.find('{') else {
                next.push(pat.clone());
                continue;
            };
            let close = open + pat[open..].find('}')?;
            let body = &pat[open + 1..close];
            any = true;
            for alt in body.split(',') {
                if next.len() >= MAX_ALTERNATIVES {
                    return None;
                }
                next.push(format!("{}{}{}", &pat[..open], alt, &pat[close + 1..]));
            }
        }
        current = next;
        if !any {
            break;
        }
    }
    Some(current)
}

/// 通配模式可能匹配到的第一个敏感样例对应的类别文案（卡片展示用）。
fn matched_sensitive_sample_kind(pattern: &str) -> Option<&'static str> {
    let basename = pattern.rsplit(['/', '\\']).next().unwrap_or(pattern);
    let glob = glob::Pattern::new(basename).ok()?;
    SENSITIVE_GLOB_SAMPLES.iter().find_map(|sample| {
        glob.matches_with(sample, glob_match_options())
            .then(|| sensitive_basename(sample))
            .flatten()
    })
}

/// 单个 Grep 文件过滤模式是否可能读到敏感文件。
///
/// - 字面量敏感 basename（`include_pattern=".env"`、`"config/id_rsa"`）→
///   `HitKind::Sensitive`（每次都问，不能保存授权）；
/// - 通配模式（`*.env`、`**/.env*`、`*`、`**/*`、`*.pem`）→ 用 `glob_pattern_is_safe`
///   判断：不可能匹配任一敏感样例就放行，可能匹配则 `HitKind::Dynamic`（不可保存，
///   但用户可「允许一次」）；
/// - 无通配、也不是敏感名的字面量（`src`、`.env.example`）→ 放行；
/// - 空模式放行：Grep 执行层对空 include 不会产出任何文件。
///
/// `exclude_pattern` 也走同一规则（保守：宁可多问一次）。
fn pattern_hit_kind(pattern: &str) -> Option<(&'static str, HitKind)> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return None;
    }
    let basename = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    if pattern_has_glob_meta(basename) {
        let alternatives = if basename.contains(['{', '}']) {
            match expand_brace_alternatives(trimmed) {
                Some(alts) if !alts.is_empty() => alts,
                _ => return Some((DYNAMIC, HitKind::Dynamic)),
            }
        } else {
            vec![trimmed.to_string()]
        };
        let mut hit_kind = None;
        for alt in alternatives {
            if glob_pattern_is_safe(&alt) {
                continue;
            }
            let kind = matched_sensitive_sample_kind(&alt).unwrap_or(DYNAMIC);
            if kind != DYNAMIC {
                return Some((kind, HitKind::Dynamic));
            }
            hit_kind = Some(DYNAMIC);
        }
        return hit_kind.map(|kind| (kind, HitKind::Dynamic));
    }
    if let Some(kind) = sensitive_path(trimmed) {
        return Some((kind, HitKind::Sensitive));
    }
    // 无通配但写法怪异（`--config=.env`）仍按字面量敏感处理；`src`、`.env.example` 放行。
    check_literal_path(trimmed).map(|kind| (kind, HitKind::Sensitive))
}

/// 门闸命中的类别：直接命中敏感文件名，还是无法静态判断的展开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitKind {
    /// 直接访问敏感文件名本身（`cat .env`、`Read .env`、`find . -name .env`）：
    /// 每次必问，不能保存授权。
    Sensitive,
    /// 无法静态判断的动态展开（`cat $FILE`、`for d in src/*/; do cat $d/.env`）：
    /// 需要确认，但同一形状的调用可由用户选择本会话/总是允许（窄规则）。
    Dynamic,
}

/// 门闸入口（兼容旧调用）：命中类别文案。
#[cfg(test)]
pub fn guard_hit(tool_name: &str, args: &serde_json::Value) -> Option<&'static str> {
    guard_hit_kind(tool_name, args).map(|(kind, _)| kind)
}

/// 命中文案是否属于「动态展开」而非直接访问敏感文件名。
pub fn hit_is_dynamic(hit: &str) -> bool {
    hit == DYNAMIC
}

/// 动态命中的命令能否为「完全相同的命令」保存窄授权。
///
/// 只接受不含未绑定变量、非只读命令替换的确定性命令：
/// - `cat $FILE` 里的变量下次可能是 `.env`，不能按命令文本保存授权；
/// - `cat $(echo x)` / `for d in src/*/; do ... $d ...; done` 对同一命令文本
///   行为确定，可以按完全相同的命令保存。
pub fn dynamic_grantable(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_COMMAND_CHARS {
        return false;
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .is_err()
    {
        return false;
    }
    let Some(tree) = parser.parse(trimmed, None) else {
        return false;
    };
    let root = tree.root_node();
    if root.has_error() || root.descendant_count() > MAX_NODES {
        return false;
    }
    let mut analyzer = Analyzer {
        source: trimmed,
        commands: 0,
        depth: 0,
        strict_commands: 0,
        last_substitution_strict: false,
        last_substitution_unbound: false,
        unsafe_dynamic: 0,
        pipeline_input_unguarded: false,
    };
    let mut bindings = Bindings::default();
    let hit = analyzer.visit(root, &mut bindings);
    hit == Some(DYNAMIC) && analyzer.unsafe_dynamic == 0
}

/// 门闸入口：返回命中类别与类别（直接敏感文件 / 动态展开）。
///
/// 工具覆盖面：
/// - Bash：扫 `command` 字符串；
/// - 其余带路径参数的工具（Read/Write/Edit 家族/Grep/Glob/LS/LSP/Notebook/
///   ReadManyFiles）：扫 `file_path`/`path`/`notebook_path`/`paths`；
/// - Grep 额外扫 `dir_path` 别名与文件过滤模式（`include_pattern` 及旧别名、
///   `exclude_pattern`、`file_types`）：模式可能匹配敏感文件名即按动态命中，
///   字面量敏感名按直接敏感命中。只对 Grep 生效——其它工具的 `dir_path` 语义不同。
///
/// 先查路径再查模式：`path="src/.env"` 这类直接访问优先归为 `Sensitive`。
///
/// MCP 工具（`mcp__*`）不在此列——参数 schema 形态未知，强扫只会误报。
pub fn guard_hit_kind(
    tool_name: &str,
    args: &serde_json::Value,
) -> Option<(&'static str, HitKind)> {
    if !enabled() || args.is_null() {
        return None;
    }
    let tool_name = crate::core::tools::constants::resolve_registered_tool_name(tool_name);
    if tool_name == "Bash" {
        if let Some(command) = args.get("command").and_then(|v| v.as_str()) {
            return command_hit(command).map(|kind| (kind, classify_hit(kind)));
        }
        return None;
    }
    if tool_name.starts_with("mcp__") {
        return None;
    }
    let mut paths = path_args(args);
    if tool_name == "Grep" {
        paths.extend(grep_path_args(args));
    }
    for path in paths {
        if let Some(kind) = sensitive_path(&path) {
            return Some((kind, HitKind::Sensitive));
        }
    }
    if tool_name == "Grep" {
        for pattern in grep_pattern_args(args) {
            if let Some(hit) = pattern_hit_kind(&pattern) {
                return Some(hit);
            }
        }
    }
    None
}

fn classify_hit(kind: &'static str) -> HitKind {
    if kind == DYNAMIC {
        HitKind::Dynamic
    } else {
        HitKind::Sensitive
    }
}

/// 为动态展开命中推导「本会话 / 总是允许」可用的窄授权范围。
///
/// 返回 `Ok(Some((match_key, rule_display)))`：
/// - `match_key` 是运行时会话授权的匹配键（当前命令的规范化指纹）；
/// - `rule_display` 是给用户看的窄规则说明（例如 `Bash: 当前命令的前缀…`）。
///
/// 返回 `Err(原因)` 表示该调用**不能保存**授权（`cat $FILE` 这类变量本身
/// 可能指向任意敏感文件；含 `$(...)`/反引号/重定向的命令无法安全限定）。
pub fn narrow_grant_scope(
    tool_name: &str,
    args: &serde_json::Value,
    hit: &'static str,
) -> Result<Option<(String, String)>, String> {
    if classify_hit(hit) == HitKind::Sensitive {
        return Err(
            crate::core::i18n::t1("ui.confirm.reason.sensitive_not_savable").replace("{hit}", hit),
        );
    }
    let canonical = crate::core::tools::constants::resolve_registered_tool_name(tool_name);
    if canonical != "Bash" {
        return Err(crate::core::i18n::t1("ui.confirm.reason.no_narrow_rule"));
    }
    let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
        return Err(crate::core::i18n::t1("ui.confirm.reason.no_command"));
    };
    if !dynamic_grantable(command) {
        return Err(crate::core::i18n::t1(
            "ui.confirm.reason.variable_expansion",
        ));
    }
    match derive_bash_narrow_rule(command) {
        Some((match_key, rule_display)) => Ok(Some((match_key, rule_display))),
        None => Err(crate::core::i18n::t1("ui.confirm.reason.no_narrow_rule")),
    }
}

/// 窄规则推导：只对**完全相同的命令**保存授权。
///
/// - 含命令替换 / 反引号 / 重定向 / 变量展开的命令：不可保存（无法安全限定范围）；
/// - 其余动态命中：按规范化后的完整命令文本做指纹，生成 `Bash(exact: <命令>)`，
///   该规则只匹配同一条命令，不匹配其它命令，也不会匹配任何敏感文件名调用。
fn derive_bash_narrow_rule(command: &str) -> Option<(String, String)> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 500 {
        return None;
    }
    // 重定向 / 反引号 / 多行命令无法用文本指纹稳定匹配；`$(...)` 与目录循环
    // 的命令文本本身是确定的（是否可保存由 `dynamic_grantable` 判定）。
    if trimmed.contains(['`', '>', '<']) || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let match_key = exact_command_key(trimmed);
    Some((
        match_key,
        format!("Bash(exact: {})", truncate_display(trimmed, 80)),
    ))
}

/// 规范化命令指纹：折叠空白后做稳定哈希，避免把整条命令原样写进授权表。
fn exact_command_key(command: &str) -> String {
    let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in normalized.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    format!("bash-exact:{hash:016x}")
}

fn truncate_display(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

/// 判断一条命令是否与已保存的窄规则匹配（用于测试与诊断）。
/// 窄规则只匹配规范化后完全相同的命令。
#[cfg(test)]
pub fn narrow_rule_matches(rule_display: &str, command: &str) -> bool {
    let rule_display = rule_display.trim();
    let Some(displayed) = rule_display
        .strip_prefix("Bash(exact: ")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    let command = command.trim();
    if command.chars().count() > 80 {
        return false;
    }
    displayed == command
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hit(tool: &str, args: serde_json::Value) -> Option<&'static str> {
        guard_hit(tool, &args)
    }

    /// 把字符串包成 shell 单引号字面量（内部单引号用 '\'' 转义）。
    fn shell_single_quote(text: &str) -> String {
        format!("'{}'", text.replace('\'', "'\\''"))
    }

    #[test]
    fn env_file_hits_and_template_exempt() {
        assert_eq!(hit("Read", json!({"file_path": ".env"})), Some(".env"));
        assert_eq!(
            hit("Read", json!({"file_path": "D:/proj/.env"})),
            Some(".env")
        );
        assert_eq!(
            hit("Read", json!({"file_path": "D:/proj/.env.local"})),
            Some(".env.*")
        );
        assert_eq!(
            hit("Read", json!({"file_path": ".env.example"})),
            None,
            "模板文件不问"
        );
        assert_eq!(hit("Read", json!({"file_path": ".env.dist"})), None);
        assert_eq!(
            hit("Read", json!({"file_path": "config/.env"})),
            Some(".env"),
            "挪进子目录还是 .env"
        );
        assert_eq!(hit("Read", json!({"file_path": "my.env"})), None);
        assert_eq!(hit("Read", json!({"file_path": ".environment"})), None);
    }

    #[test]
    fn pem_and_ssh_keys() {
        assert_eq!(
            hit("Read", json!({"file_path": "server.pem"})),
            Some("*.pem")
        );
        assert_eq!(
            hit("Read", json!({"file_path": "server.PEM"})),
            Some("*.pem")
        );
        assert_eq!(hit("Read", json!({"file_path": "pem"})), None);
        assert_eq!(
            hit("Read", json!({"file_path": "~/.ssh/id_rsa"})),
            Some(SSH_KEY_KIND)
        );
        assert_eq!(
            hit("Read", json!({"file_path": "id_rsa.pub"})),
            None,
            "公钥放行"
        );
        assert_eq!(
            hit("Read", json!({"file_path": "id_rsa.bak"})),
            Some(SSH_KEY_KIND)
        );
        assert_eq!(
            hit("Read", json!({"file_path": "id_ed25519"})),
            Some(SSH_KEY_KIND)
        );
        assert_eq!(
            hit("Read", json!({"file_path": "id_ecdsa"})),
            Some(SSH_KEY_KIND)
        );
        assert_eq!(
            hit("Read", json!({"file_path": ".git-credentials"})),
            Some(".git-credentials")
        );
    }

    #[test]
    fn bash_command_scan() {
        assert_eq!(hit("Bash", json!({"command": "cat .env"})), Some(".env"));
        assert_eq!(
            hit(
                "Bash",
                json!({"command": "grep -r token /home/u/proj/.env"})
            ),
            Some(".env")
        );
        assert_eq!(
            hit("Bash", json!({"command": "'cat' '.env'"})),
            Some(".env"),
            "引号不豁免"
        );
        assert_eq!(
            hit("Bash", json!({"command": "cat .environment"})),
            None,
            "字符边界：.environment 不命中"
        );
        assert_eq!(
            hit("Bash", json!({"command": "cat x.env y.pem"})),
            Some("*.pem")
        );
        assert_eq!(
            hit("Bash", json!({"command": "ssh-keygen -t rsa -f id_rsa"})),
            Some(SSH_KEY_KIND)
        );
        assert_eq!(
            hit(
                "Bash",
                json!({"command": "git commit -m 'have a .env day'"})
            ),
            None,
            "引号内的句子是一个词（shell argv 语义），basename=day 不命中"
        );
        assert_eq!(
            hit("Bash", json!({"command": "echo hello > out.txt"})),
            None
        );
    }

    #[test]
    fn bash_assignments_options_and_quote_concatenation_are_guarded() {
        for command in [
            "VAR=.env; cat $VAR",
            "cat --config=.env",
            "cat .e\"\"nv",
            "cat '.e'nv",
            "cat $(echo .env)",
        ] {
            assert_eq!(command_hit(command), Some(".env"), "{command}");
        }
        for command in [
            "cat $VAR",
            "cat \"$VAR\"",
            "cat $(printf hidden)",
            "cat `printf hidden`",
        ] {
            assert_eq!(
                command_hit(command),
                Some("dynamic shell expansion"),
                "{command}"
            );
        }
        assert_eq!(command_hit("printf '$VAR'"), None);
        assert_eq!(command_hit("cat '.env.example'"), None);
        assert_eq!(command_hit("git commit -m 'have a .env day'"), None);
    }

    #[cfg(unix)]
    #[test]
    fn bash_escape_sequences_cannot_hide_literal_sensitive_paths() {
        assert_eq!(command_hit("cat .e\\nv"), Some(".env"));
        assert_eq!(command_hit("cat .en\\\nv"), Some(".env"));
        assert_eq!(command_hit("printf \\$VAR"), None);
    }

    #[test]
    fn windows_sensitive_paths_are_recognized_on_all_hosts() {
        assert_eq!(sensitive_path("C:\\project\\.env"), Some(".env"));
        assert_eq!(sensitive_path("C:\\project\\id_rsa"), Some(SSH_KEY_KIND));
    }

    #[test]
    fn non_path_and_mcp_tools_do_not_scan() {
        assert_eq!(hit("Grep", json!({"path": "src", "pattern": ".env"})), None);
        assert_eq!(
            hit("Grep", json!({"path": "config/.env.mock"})),
            Some(".env.*"),
            "path 参数仍要扫——它就是被翻开的目标"
        );
        assert_eq!(
            hit("mcp__fs__read", json!({"file_path": ".env"})),
            None,
            "MCP 工具 schema 未知，不强扫"
        );
        assert_eq!(hit("Bash", json!({"command": "ls"})), None);
    }

    #[test]
    fn acceptance_cases() {
        // 命中用例
        for (command, expected) in [
            ("cat $FILE", Some("dynamic shell expansion")),
            ("for f in .env; do cat $f; done", Some(".env")),
            ("X=.env; cat $X", Some(".env")),
            ("bash -c 'cat .env'", Some(".env")),
            ("cd /tmp && cat .env", Some(".env")),
        ] {
            let got = command_hit(command);
            assert_eq!(got, expected, "{command}");
        }
        // 命令替换：允许返回具体类别或 dynamic（都算命中）。
        let subst = command_hit("cat $(echo .env)");
        assert!(
            matches!(subst, Some(".env") | Some("dynamic shell expansion")),
            "cat $(echo .env) => {subst:?}"
        );
        // 不命中用例
        for command in [
            "printf '$VAR'",
            "for t in a b; do echo \"=== $t ===\"; cargo test --lib \"$t\" | tail -15; done",
            "for t in agent::x; do echo \"=== $t ===\" ; cargo test --lib \"$t\" -- --test-threads=1 --nocapture 2>&1 | tail -15; done",
            "cat .environment",
            "echo $HOME",
            "cd /mnt/h/test/starcode && for t in agent::reference_guards commands::memory::tests::x; do echo \"=== $t ===\"; cargo test --lib \"$t\" -- --test-threads=1 --nocapture 2>&1 | tail -15; done",
        ] {
            assert_eq!(command_hit(command), None, "{command}");
        }
    }

    #[test]
    fn subcommand_splitting_and_redirects() {
        // 命中：任意一个子命令命中整条命令就算命中
        for (command, expected) in [
            ("cd /tmp && cat .env", ".env"),
            ("false || cat .env", ".env"),
            ("true ; cat .env", ".env"),
            ("cat .env | grep x", ".env"),
            ("echo hi\ncat .env", ".env"),
            ("( cat .env )", ".env"),
            ("{ cat .env; }", ".env"),
            ("cat < .env", ".env"),
            ("cmd > .env", ".env"),
            ("cmd >> .env", ".env"),
            ("cmd 2> .env", ".env"),
            ("cmd &> .env", ".env"),
            ("cat > .env <<EOF\nsecret\nEOF\n", ".env"),
            ("echo $HOME > .env", ".env"),
            ("while read line; do echo $line; done < .env", ".env"),
            ("[[ -f .env ]]", ".env"),
            ("[ -f .env ]", ".env"),
        ] {
            assert_eq!(command_hit(command), Some(expected), "{command}");
        }
        // 不命中：只读/无关子命令
        for command in [
            "cat x 2>&1 | tail",
            "cat x |& tail",
            "cd /tmp && echo done",
            "ls -la",
            "cargo test --lib agent::x",
            "git commit -m 'have a .env day'",
        ] {
            assert_eq!(command_hit(command), None, "{command}");
        }
    }

    #[test]
    fn dynamic_expansion_refinement() {
        // 未绑定变量出现在路径位置或读写命令参数：动态命中
        for command in [
            "cat $FILE",
            "cat \"$VAR\"",
            "X=$Y; cat $X",
            "cat $X$Y",
            "cat $X[0]",
            "cat < $IN",
            "env X=.env cat $X",
            "if [ -f $F ]; then cat $F; fi",
        ] {
            assert_eq!(
                command_hit(command),
                Some("dynamic shell expansion"),
                "{command}"
            );
        }
        // 命令替换 / 进程替换：执行代码，动态命中
        for command in [
            "cat $(printf hidden)",
            "cat `printf hidden`",
            "diff <(cat x) y",
            "eval \"cat $X\"",
            "bash -c \"cat \\$X\"",
            "sh -c 'cat $X'",
        ] {
            assert_eq!(
                command_hit(command),
                Some("dynamic shell expansion"),
                "{command}"
            );
        }
        // 惰性：同一条命令内字面量绑定的变量不命中
        for command in [
            "printf '$VAR'",
            "echo $HOME",
            "for f in a b; do echo $f; done",
            "for t in a b; do echo \"=== $t ===\"; cargo test --lib \"$t\" | tail -15; done",
            "X=a; cat \"$X\"",
            "a=1 b=2 cat $a",
            "for ((i=0;i<3;i++)); do cat $i; done",
        ] {
            assert_eq!(command_hit(command), None, "{command}");
        }
        // 字面量值本身仍查敏感文件名
        assert_eq!(command_hit("for f in .env; do echo $f; done"), Some(".env"));
        assert_eq!(command_hit("X=.env; cat $X"), Some(".env"));
        assert_eq!(command_hit("X=(.env foo); cat $X"), Some(".env"));
        assert_eq!(
            command_hit("for f in a b; do cat $f > .env; done"),
            Some(".env")
        );
        // 动态列表
        assert_eq!(
            command_hit("for f in *.env; do cat $f; done"),
            Some("dynamic shell expansion")
        );
        assert_eq!(
            command_hit("for f in; do cat $f; done"),
            Some("dynamic shell expansion")
        );
        // 展开默认值里的字面量
        assert_eq!(command_hit("cat ${X:-.env}"), Some(".env"));
    }

    #[test]
    fn nested_command_strings() {
        for (command, expected) in [
            ("bash -c 'cat .env'", ".env"),
            ("bash -ec 'cat .env'", ".env"),
            ("sh -c \"cat .env\"", ".env"),
            ("eval cat .env", ".env"),
            ("trap 'cat .env' EXIT", ".env"),
            ("sudo cat .env", ".env"),
            ("timeout 5 cat .env", ".env"),
            ("bash <<EOF\ncat .env\nEOF\n", ".env"),
            ("cat <<EOF\n$(cat .env)\nEOF\n", ".env"),
        ] {
            assert_eq!(command_hit(command), Some(expected), "{command}");
        }
        // 带引号的 heredoc 不展开 $(...)：不执行，不命中
        assert_eq!(command_hit("cat <<'EOF'\n$(cat .env)\nEOF\n"), None);
        assert_eq!(command_hit("bash -c 'cat .environment'"), None);
    }

    #[test]
    fn fail_closed_on_syntax_errors_and_limits() {
        // 语法错误 → 动态命中
        for command in ["cat 'unterminated", "echo \"unterminated", "if then fi"] {
            assert_eq!(
                command_hit(command),
                Some("dynamic shell expansion"),
                "{command}"
            );
        }
        // 超过长度上限 → 动态命中（不截断）
        let long = format!("cat {}x", "a".repeat(MAX_COMMAND_CHARS));
        assert_eq!(command_hit(&long), Some("dynamic shell expansion"));
        // 恰好在上限内的长命令不应卡住，且能正确判断
        let pad = "a".repeat(MAX_COMMAND_CHARS - 20);
        let ok = format!("cat {pad} > out.txt");
        assert_eq!(command_hit(&ok), None);
        // 嵌套深度上限：超过 MAX_DEPTH 一律动态（直接调用带深度参数的入口）
        assert_eq!(
            command_hit_depth("cat .env", MAX_DEPTH + 1),
            Some("dynamic shell expansion")
        );
        // 正常 3 层嵌套仍能识别具体类别
        let mut shallow = String::from("cat .env");
        for _ in 0..3 {
            shallow = format!("bash -c {}", shell_single_quote(&shallow));
        }
        assert_eq!(command_hit(&shallow), Some(".env"));
    }

    #[test]
    fn long_command_parses_quickly() {
        // 10000 字符的命令必须在毫秒级完成，不能灾难性回溯。
        let command = format!("cat {}", "x".repeat(9_000));
        let start = std::time::Instant::now();
        for _ in 0..20 {
            let _ = command_hit(&command);
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < 2_000,
            "20 次解析耗时 {elapsed:?}，疑似性能退化"
        );
    }

    /// 写动作与可能作用于任意文件的 exec（`find . -exec rm {} +`、
    /// `find . -exec cat {} +`、`echo $(rm -rf x)`）即使命中也不能保存授权。
    #[test]
    fn write_actions_and_unfiltered_exec_are_not_grantable() {
        for command in [
            "find . -exec rm {} +",
            "find . -exec cat {} +",
            "find . -delete",
            "echo $(rm -rf x)",
            "cat $FILE",
            "rm -rf $DIR",
        ] {
            assert_eq!(
                command_hit(command),
                Some("dynamic shell expansion"),
                "{command}"
            );
            assert!(!dynamic_grantable(command), "{command}");
        }
        // 带安全过滤器且只读目标的 exec：按只读规则放行。
        assert_eq!(
            command_hit("find . -name '*.rs' -exec cat {} + | wc -l"),
            None
        );
    }

    /// 真实命令（for 目录循环 + find -name '*.rs' -exec cat + wc/sort/head）：
    /// 动态展开只出现在只读/纯输出命令里，不命中。
    #[test]
    fn readonly_dynamic_loop_command_is_not_flagged() {
        let real = r#"cd /mnt/h/test/starcode && ls src && echo "---" && for d in src/*/; do echo "$d $(find $d -name '*.rs' | wc -l) files $(find $d -name '*.rs' -exec cat {} + | wc -l) lines"; done | sort -t' ' -k4 -nr | head -30"#;
        assert_eq!(command_hit(real), None, "{real}");
    }

    /// 细化规则的正例：`for d in src/*/` 的目录通配、只读命令里的循环变量、
    /// 纯输出命令里的只读命令替换不命中。
    #[test]
    fn readonly_dynamic_expansions_are_allowed() {
        for command in [
            "for d in src/*/; do echo $d; done",
            "for d in src/*/; do cat $d; done",
            "for f in *.rs; do cat $f; done",
            "echo $(ls)",
            "echo $(wc -l src/lib.rs)",
            "ls $DIR",
            "stat $PATH",
        ] {
            assert_eq!(command_hit(command), None, "{command}");
        }
    }

    /// 细化规则的保留项：变量可能指向任意文件、写动作、exec 目标、
    /// 可能匹配敏感文件名的通配仍按动态命中。
    #[test]
    fn dangerous_dynamic_expansions_still_hit() {
        for command in [
            "cat $FILE",
            "cat $(echo x)",
            "rm -rf $DIR",
            "echo $(rm -rf x)",
            "find . -exec rm {} +",
            "find . -exec cat {} +",
            "find . -delete",
            "for f in *.env; do cat $f; done",
            "for f in *; do cat $f; done",
            "echo $SECRET > $OUT",
        ] {
            assert_eq!(
                command_hit(command),
                Some("dynamic shell expansion"),
                "{command}"
            );
        }
        assert_eq!(command_hit("bash -c 'cat .env'"), Some(".env"));
    }

    /// 动态命中可保存性的区分：变量展开（可能指向任意文件）不可保存；
    /// 确定性命令（`cat $(echo x)`、目录循环）可按完全相同的命令保存。
    #[test]
    fn dynamic_hits_distinguish_grantable_from_variable_expansion() {
        assert!(!dynamic_grantable("cat $FILE"));
        assert!(!dynamic_grantable("rm -rf $DIR"));
        assert!(!dynamic_grantable("cat $(echo $FILE)"));
        assert!(!dynamic_grantable("cat $(rm -rf x)"));
        assert!(dynamic_grantable("cat $(printf hidden)"));
        assert!(dynamic_grantable("cat $(echo x)"));
        // 可能匹配敏感文件名的通配（`*.env`）不可保存；已按只读规则放行的
        // 目录循环不再命中，自然也没有可保存的授权。
        assert!(!dynamic_grantable("for f in *.env; do cat $f; done"));
        assert_eq!(command_hit("for d in src/*/; do cat $d; done"), None);
    }

    /// 窄规则只匹配规范化后完全相同的命令，且不会覆盖 `.env` 等敏感调用。
    #[test]
    fn narrow_rule_is_exact_and_never_matches_sensitive_commands() {
        let command = "cat $(echo x)";
        let args = serde_json::json!({"command": command});
        let hit = guard_hit_kind("Bash", &args).expect("dynamic hit");
        assert_eq!(hit.1, HitKind::Dynamic);
        let (key, rule) = narrow_grant_scope("Bash", &args, hit.0)
            .expect("scope")
            .expect("grantable");
        assert!(!key.is_empty());
        assert!(rule.starts_with("Bash(exact: "), "{rule}");
        assert!(narrow_rule_matches(&rule, command));
        assert!(!narrow_rule_matches(&rule, "cat .env"));
        assert!(!narrow_rule_matches(&rule, "cat $(echo x) && cat .env"));
        assert!(!narrow_rule_matches(&rule, "cat $(echo y)"));

        // 直接敏感文件与变量展开：不可保存，并说明原因。
        let direct = guard_hit_kind("Bash", &serde_json::json!({"command": "cat .env"}))
            .expect("sensitive hit");
        assert_eq!(direct.1, HitKind::Sensitive);
        assert!(narrow_grant_scope(
            "Bash",
            &serde_json::json!({"command": "cat .env"}),
            direct.0
        )
        .is_err());
        let variable = guard_hit_kind("Bash", &serde_json::json!({"command": "cat $FILE"}))
            .expect("dynamic hit");
        assert_eq!(variable.1, HitKind::Dynamic);
        assert!(narrow_grant_scope(
            "Bash",
            &serde_json::json!({"command": "cat $FILE"}),
            variable.0
        )
        .is_err());
    }

    /// `find -execdir` 与 `fd -x/--exec-batch` 的边界：
    /// 无安全过滤器或非只读目标一律命中且不可保存；只读目标 + 不可能命中
    /// 敏感名的过滤器保持放行。
    #[test]
    fn execdir_and_fd_exec_boundaries() {
        // 命中（动态或直接敏感）且不可保存
        for command in [
            "find . -execdir cat {} +",
            "find . -execdir cat {} \\;",
            "find . -execdir cat {} \\; -name '*.rs'",
            "find . -name '*.env' -execdir cat {} \\;",
            "find . -name '*' -exec cat {} \\;",
            "find . -iname '*.pem' -exec cat {} \\;",
            "find . -name '*.rs' -exec cat {} \\; -o -name '*.env'",
            "find . -name '*.rs' -exec cat {} \\; -delete",
            "find . -name '*.rs' -exec sh -c 'cat .env' \\;",
            "find . -name '*.rs' -exec grep $PAT {} \\;",
            "fd -x cat {}",
            "fd --exec-batch cat {}",
            "fd -X rm {}",
            "fd -e rs -X rm {}",
            "fd -e env -x cat {}",
            "fd -e pem -x cat {}",
            "fd -g '*.env' -x cat {}",
            "fd -H -x cat {}",
        ] {
            assert!(command_hit(command).is_some(), "应命中：{command}");
            assert!(!dynamic_grantable(command), "不可保存：{command}");
        }
        // exec 参数里的字面量敏感路径归为直接敏感命中
        for command in [
            "find . -exec cat .env \\;",
            "find . -name '*.rs' -exec cat .env \\;",
            "find . -name '*.rs' -exec grep -f .env {} \\;",
            "find . -execdir cat .env \\;",
        ] {
            assert_eq!(command_hit(command), Some(".env"), "{command}");
            assert_eq!(
                guard_hit_kind("Bash", &json!({"command": command})).map(|(_, k)| k),
                Some(HitKind::Sensitive),
                "{command}"
            );
        }
        // 非只读目标不可保存
        for command in [
            "find . -exec rm {} +",
            "find . -exec cat {} +",
            "fd -X rm {}",
            "fd -x rm {}",
        ] {
            assert_eq!(
                guard_hit_kind("Bash", &json!({"command": command})).map(|(_, k)| k),
                Some(HitKind::Dynamic),
                "{command}"
            );
            assert!(!dynamic_grantable(command), "{command}");
        }
        // 只读目标 + 不可能命中敏感名的过滤器：放行
        for command in [
            "find . -name '*.rs' -execdir cat {} \\;",
            "find . -name '*.rs' -exec cat {} + | wc -l",
            "fd -e rs -x cat {}",
            "fd --extension rs --exec-batch cat {}",
            "fd . -e rs -x cat {} \\;",
            "fd -e rs -x cat {} \\;",
        ] {
            assert_eq!(command_hit(command), None, "{command}");
        }
        // 过滤器含通配/否定/逻辑组合或位于 exec 之后：放行前提不成立
        for command in [
            "find . -name '*.rs' -o -name '*.env' -exec cat {} \\;",
            "find . ! -name '*.rs' -exec cat {} \\;",
            "find . -name '*.rs' -exec cat {} \\; -name '*.env'",
            "find . -exec $CMD {} \\;",
            "fd -e 'r*' -x cat {}",
            "fd -x grep -e foo {}",
            "fd -x cat {} -e rs",
        ] {
            assert!(command_hit(command).is_some(), "应命中：{command}");
            assert!(!dynamic_grantable(command), "不可保存：{command}");
        }
        // xargs 已纳入（见 check_xargs 与 xargs_pipeline_boundaries）：
        // 管道上一段是没有安全过滤器的 find，只读目标 cat 也不能放行。
        assert_eq!(command_hit("find . | xargs cat"), Some(DYNAMIC));
        assert!(!dynamic_grantable("find . | xargs cat"));
        assert_eq!(command_hit("ls | xargs rm"), Some(DYNAMIC));
        assert!(!dynamic_grantable("ls | xargs rm"));
    }

    /// `xargs` 管道边界：按其后的目标命令判定（失败关闭）。
    /// 只读/纯输出目标 + 来源受约束时放行；写目标、无目标、动态目标、参数展开、
    /// 字面量敏感路径与无过滤器 find/fd 来源一律命中且不可保存。
    #[test]
    fn xargs_pipeline_boundaries() {
        // 放行：只读/纯输出目标，且来源不是无过滤器的 find/fd
        for command in [
            "find . -name '*.rs' | xargs cat",
            "find . -name '*.rs' -type f | xargs grep -n foo",
            "ls | xargs wc -l",
            "ls | xargs echo",
            "ls | xargs printf '%s\\n'",
            "find . -name '*.rs' -print0 | xargs -0 cat",
            "find . -name '*.rs' -print0 | xargs -0 -r wc -l",
            "ls | xargs -n 1 -P 4 cat",
            "ls | xargs -I {} cat {}",
            "xargs cat < list",
            "cat list | xargs head -n 5",
            "find . -name '*.rs' -exec cat {} + | xargs cat",
            "sudo xargs cat",
        ] {
            assert_eq!(command_hit(command), None, "应放行：{command}");
        }
        // 命中且不可保存
        for command in [
            "find . | xargs cat",
            "find . | xargs head -n 5",
            "find . | xargs -0 cat",
            "find . | head -n 5 | xargs cat",
            "find . | wc -l | xargs cat",
            "fd | xargs cat",
            "fd . | xargs cat",
            "find . ! -name '*.rs' | xargs cat",
            "find . -name '*.rs' -o -name '*.env' | xargs cat",
            "find . -exec cat {} + | xargs cat",
            "ls | xargs rm",
            "ls | xargs rm -rf",
            "ls | xargs mv dest",
            "ls | xargs chmod 600",
            "ls | xargs sh -c 'cat .env'",
            "find . | xargs sh -c 'rm -rf {}'",
            "ls | xargs python script.py",
            "ls | xargs find . -name '*.rs'",
            "xargs $CMD",
            "xargs $(echo cat)",
            "find . | xargs",
            "xargs -0",
            "xargs -a $FILE cat",
            "find . | xargs cat $FILE",
            "find . | xargs grep $PAT",
            "find . | xargs cat $(echo x)",
            "find . | xargs -- cat",
        ] {
            assert!(command_hit(command).is_some(), "应命中：{command}");
            assert!(!dynamic_grantable(command), "不可保存：{command}");
        }
        // 字面量敏感路径：归为直接敏感命中（HitKind::Sensitive）
        for (command, expected) in [
            ("xargs cat .env", ".env"),
            ("xargs -a .env cat", ".env"),
            ("xargs --arg-file=.env cat", ".env"),
            ("xargs -a config/.env wc -l", ".env"),
            ("xargs -a.env cat", ".env"),
            ("ls | xargs cat .env", ".env"),
            ("ls | xargs grep -f .env", ".env"),
            ("xargs sh -c 'cat .env'", ".env"),
            (
                "find . -name '*.rs' | xargs grep secret id_rsa",
                SSH_KEY_KIND,
            ),
        ] {
            assert_eq!(command_hit(command), Some(expected), "{command}");
            assert_eq!(
                guard_hit_kind("Bash", &json!({"command": command})).map(|(_, k)| k),
                Some(HitKind::Sensitive),
                "{command}"
            );
        }
        // 命中类别：无过滤器 find 来源与写目标/无目标/动态目标是 Dynamic
        for command in [
            "find . | xargs cat",
            "ls | xargs rm",
            "find . | xargs",
            "xargs $CMD",
            "find . | xargs cat $FILE",
        ] {
            assert_eq!(
                guard_hit_kind("Bash", &json!({"command": command})).map(|(_, k)| k),
                Some(HitKind::Dynamic),
                "{command}"
            );
        }
        // xargs 选项解析：带取值选项后面的第一个非选项参数是目标命令
        assert_eq!(command_hit("ls | xargs -n 1 echo"), None);
        assert_eq!(command_hit("ls | xargs -P 4 -L 2 echo"), None);
        assert_eq!(command_hit("ls | xargs -d '\\n' wc -l"), None);
        assert_eq!(command_hit("ls | xargs -- echo"), None);
        // `-I {}` 的 `{}` 是占位符，不是文件路径
        assert_eq!(command_hit("ls | xargs -I {} cat {}"), None);
    }

    #[test]
    fn env_var_disables_gate() {
        // enabled() 用 OnceLock 缓存全局值，测试只能测它背后的解析函数。
        assert!(parse_flag(None));
        assert!(parse_flag(Some("1")));
        assert!(parse_flag(Some("true")));
        assert!(!parse_flag(Some("0")));
        assert!(!parse_flag(Some("false")));
        assert!(!parse_flag(Some("OFF")));
    }

    /// Grep 的文件过滤模式可能读到 `.env` / `*.pem` / SSH 私钥时必须弹敏感确认；
    /// 不可能命中的模式（`*.rs`、`src/**/*.ts`）放行。
    #[test]
    fn grep_include_pattern_and_file_types_hit_sensitive_paths() {
        // 可能匹配敏感文件名 → Dynamic（不可保存，可允许一次）
        let wildcard = guard_hit_kind(
            "Grep",
            &json!({"query": "API_KEY", "include_pattern": "**/.env*"}),
        )
        .expect("wildcard include must hit");
        assert_eq!(wildcard.1, HitKind::Dynamic);
        assert!(matches!(wildcard.0, ".env" | ".env.*" | DYNAMIC));

        for args in [
            json!({"query": "x", "include_pattern": "*"}),
            json!({"query": "x", "include_pattern": "*.env"}),
            json!({"query": "x", "include_pattern": "*.pem"}),
            json!({"query": "x", "include_pattern": "**/*"}),
            json!({"query": "x", "include_pattern": "id_rsa*"}),
            json!({"query": "x", "include_pattern": "*.{rs,env}"}),
            json!({"query": "x", "file_types": ["env"]}),
            json!({"query": "x", "file_types": [".pem"]}),
            json!({"query": "x", "exclude_pattern": "**/*.env"}),
            json!({"query": "x", "include": "*.env"}),
            json!({"query": "x", "glob": "**/.env*"}),
            json!({"query": "x", "Glob": "*.pem"}),
            json!({"query": "x", "file_pattern": "*.env"}),
        ] {
            let hit = guard_hit_kind("Grep", &args).unwrap_or_else(|| panic!("{args}"));
            assert_eq!(hit.1, HitKind::Dynamic, "{args}");
        }

        // 字面量敏感名 → Sensitive（每次都问，不能保存）。
        // `exclude_pattern="**/.env"` 同样按字面量敏感命中（保守：宁可多问一次，
        // 见模块头与报告「取舍」一节）。
        for args in [
            json!({"query": "x", "include_pattern": ".env"}),
            json!({"query": "x", "include_pattern": "config/id_rsa"}),
            json!({"query": "x", "include_pattern": "src/.env.prod"}),
            json!({"query": "x", "exclude_pattern": "**/.env"}),
        ] {
            let hit = guard_hit_kind("Grep", &args).unwrap_or_else(|| panic!("{args}"));
            assert_eq!(hit.1, HitKind::Sensitive, "{args}");
        }

        // 不可能命中敏感名 → 放行
        for args in [
            json!({"query": "x", "include_pattern": "*.rs"}),
            json!({"query": "x", "include_pattern": "src/**/*.ts"}),
            json!({"query": "x", "include_pattern": "**/*.md"}),
            json!({"query": "x", "include_pattern": "*.{rs,toml}"}),
            json!({"query": "x", "include_pattern": "src"}),
            json!({"query": "x", "include_pattern": ".env.example"}),
            json!({"query": "x", "include_pattern": ""}),
            json!({"query": "x", "file_types": ["rs"]}),
            json!({"query": "x", "file_types": ["rs", "toml"]}),
            json!({"query": "x", "exclude_pattern": "**/*.rs"}),
            json!({"query": "x", "path": "src"}),
            json!({"query": "x", "path": "src", "include_pattern": "src/*.rs"}),
            json!({"query": "x", "dir_path": "src"}),
            json!({"query": "x", "path": "src", "include_pattern": 123, "include": "*.env"}),
        ] {
            assert_eq!(guard_hit_kind("Grep", &args), None, "{args}");
        }

        // 原有 path 行为保持：指向敏感文件仍直接命中
        assert_eq!(
            guard_hit_kind("Grep", &json!({"query": "x", "path": "src/.env"})),
            Some((".env", HitKind::Sensitive))
        );
        assert_eq!(
            guard_hit_kind("Grep", &json!({"query": "x", "dir_path": "src/.env"})),
            Some((".env", HitKind::Sensitive))
        );
        // path 命中优先于模式命中
        assert_eq!(
            guard_hit_kind(
                "Grep",
                &json!({"query": "x", "path": "src/.env", "include_pattern": "*"})
            ),
            Some((".env", HitKind::Sensitive))
        );
    }

    /// 模式检查只对 Grep 生效；其它工具的同名字段不误伤。
    #[test]
    fn grep_pattern_check_is_scoped_to_grep() {
        assert_eq!(
            guard_hit_kind(
                "Read",
                &json!({"file_path": "a.rs", "include_pattern": "*"})
            ),
            None
        );
        assert_eq!(
            guard_hit_kind("Glob", &json!({"pattern": "*"})),
            None,
            "Glob 的 pattern 只列文件名，不做模式检查"
        );
        assert_eq!(
            guard_hit_kind("Glob", &json!({"dir_path": ".env"})),
            None,
            "dir_path 别名只对 Grep 生效"
        );
        assert_eq!(
            guard_hit_kind("LS", &json!({"directory": ".", "filter_ext": ["env"]})),
            None
        );
        // 大小写不敏感地归一化到注册名 Grep
        assert!(
            guard_hit_kind("GREP", &json!({"query": "x", "include_pattern": "*.env"})).is_some()
        );
        // Grep 动态命中不能保存窄授权（只接受 Bash 命令文本）
        let args = json!({"query": "x", "include_pattern": "*.env"});
        let hit = guard_hit_kind("Grep", &args).expect("dynamic hit");
        assert!(narrow_grant_scope("Grep", &args, hit.0).is_err());
    }

    /// 模式检查自身不引入 panic：花括号不配对/超多分支按不安全处理。
    #[test]
    fn grep_pattern_brace_expansion_is_fail_closed() {
        let unclosed = guard_hit_kind("Grep", &json!({"query": "x", "include_pattern": "*.{env"}))
            .expect("unclosed brace fails closed");
        assert_eq!(unclosed.1, HitKind::Dynamic);
        let many: String = (0..200)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let huge = guard_hit_kind(
            "Grep",
            &json!({"query": "x", "include_pattern": format!("*.{{{many}}}")}),
        )
        .expect("too many alternatives fails closed");
        assert_eq!(huge.1, HitKind::Dynamic);
    }
}
