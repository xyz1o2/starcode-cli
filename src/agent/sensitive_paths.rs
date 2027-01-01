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
//! 两个边界语义（都是有意的，不是漏）：
//! - **只读结果缓存会短路第二次同参数读取**：`Read .env` 第二次命中
//!   tool cache 时连 `pass_gate` 都不进，直接返回已读内容 —— 内容已在
//!   上下文里，不算「新的一次访问」。第一次被拒（未缓存）时不会有这个
//!   效果，再读还是要弹。
//! - MCP 工具不扫：schema 形态未知，强扫的误报远多于拦下的暴露。
//! - Bash 的赋值、选项与相邻引号拼接也扫描；同一条命令内用字面量绑定的变量
//!   （`for t in a b` 的循环变量、`NAME=字面量`）视为惰性不弹框，但字面量值
//!   本身仍查敏感文件名；无法静态判断的变量/命令展开（`$(...)`、反引号、
//!   进程替换、未绑定变量出现在路径或读写命令参数）保守要求确认。纯输出命令
//!   （`echo`/`printf`/`pwd`/`true`/`false`/`:`）的参数里出现未绑定变量不算命中。
//!   解析失败、语法错误、超过长度/节点/子命令/嵌套上限一律按动态命中（失败关闭）。
//!   脚本、编码路径和解释器仍可能隐藏访问，不能替代 OS 隔离。
//!
//! 与 `compact::post_compact_cleanup` 的 sensitive_patterns 不同：
//! 那边是**内容**脱敏（把已读进上下文的 api_key 值抹掉），这里是
//! **访问路径**门控（根本不让你读）。两者互补，口径不必共用。

use std::collections::HashMap;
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
    };
    let mut bindings = Bindings::default();
    analyzer.visit(root, &mut bindings)
}

/// 同一条命令内由字面量绑定的变量：变量名 → 字面量值。
#[derive(Default, Clone)]
struct Bindings {
    literal: HashMap<String, String>,
}

struct Analyzer<'a> {
    source: &'a str,
    commands: usize,
    depth: usize,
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
                // 会执行代码的展开：内部命中具体类别就返回它，否则一律动态。
                let mut inner = bindings.clone();
                if let Some(hit) = self.visit_children(node, &mut inner) {
                    return Some(hit);
                }
                Some(DYNAMIC)
            }
            "subshell" => {
                // 子 shell 的赋值不外泄到外层。
                let mut inner = bindings.clone();
                self.visit_children(node, &mut inner)
            }
            "redirected_statement" => self.visit_redirected_statement(node, bindings),
            "test_command" => self.visit_test_command(node, bindings),
            "heredoc_redirect" => self.visit_heredoc(node, bindings),
            "file_redirect" => self.visit_file_redirect(node, bindings, false),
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
        let mut pure = false;
        let mut interpreter = false;
        if let Some(body) = body {
            if let Some(cmd) = first_command(body) {
                if let Some(name) = command_base_name(cmd, self.source) {
                    pure = PURE_OUTPUT_COMMANDS.contains(&name.as_str());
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
                    if let Some(hit) = self.visit_file_redirect(*child, bindings, pure) {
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
                    if let Some(hit) = self.check_arg(item, bindings, false) {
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
        if let Some(hit) = self.check_arg(value, bindings, false) {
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
        for value in &values {
            if let Some(lit) = self.literal_text(*value) {
                if has_unescaped_glob(&lit) {
                    list_dynamic = true;
                    continue;
                }
                if let Some(kind) = check_literal_path(&lit) {
                    return Some(kind);
                }
                literals.push(lit);
            } else {
                if let Some(hit) = self.check_arg(*value, bindings, false) {
                    return Some(hit);
                }
                list_dynamic = true;
            }
        }
        if !var.is_empty() {
            if list_dynamic {
                bindings.literal.remove(&var);
            } else {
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
                            return Some(DYNAMIC);
                        }
                        _ => return Some(DYNAMIC),
                    }
                }
                match var.and_then(|v| command_bindings.literal.get(&v).cloned()) {
                    Some(value) => value,
                    None => return Some(DYNAMIC),
                }
            }
        };
        let (cmd_name, args) = self.unwrap_wrappers(&cmd_name, args);
        let base = cmd_name.rsplit(['/', '\\']).next().unwrap_or(&cmd_name);
        let pure = PURE_OUTPUT_COMMANDS.contains(&base);
        let is_interpreter = SHELL_INTERPRETERS.contains(&base);

        // 重定向目标。
        for redirect in &redirects {
            match redirect.kind() {
                "file_redirect" => {
                    if let Some(hit) = self.visit_file_redirect(*redirect, &command_bindings, pure)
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
                if let Some(hit) = self.check_arg(*arg, &command_bindings, pure) {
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
    /// - 命令替换 / 进程替换：递归内部（命中具体类别就返回），否则动态；
    /// - 未绑定变量：纯输出命令忽略，其余命令动态；
    /// - 全部变量都已字面量绑定：惰性，不命中。
    fn check_arg(
        &mut self,
        node: tree_sitter::Node,
        bindings: &Bindings,
        pure: bool,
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
                "word" | "string_content" | "raw_string" | "number" | "ansi_c_string" => {}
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
            for node in subst {
                let mut inner = bindings.clone();
                if let Some(hit) = self.visit_children(node, &mut inner) {
                    return Some(hit);
                }
            }
            return Some(DYNAMIC);
        }
        if unbound {
            return if pure { None } else { Some(DYNAMIC) };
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
                    } else if let Some(hit) = self.check_arg(n, bindings, false) {
                        return Some(hit);
                    }
                }
                "simple_expansion"
                | "expansion"
                | "command_substitution"
                | "process_substitution" => {
                    if let Some(hit) = self.check_arg(n, bindings, false) {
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
        pure: bool,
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
            let _ = pure;
            if let Some(hit) = self.check_arg(*child, bindings, false) {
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
                } else if let Some(hit) = self.check_arg(child, bindings, false) {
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

/// 门闸入口：根据工具名和参数判断这次调用是否该先问用户。
///
/// 返回 `Some(命中类别)`（如 `.env`、`*.pem`），调用方用它拼确认卡片。
/// 工具覆盖面：
/// - Bash：扫 `command` 字符串；
/// - 其余带路径参数的工具（Read/Write/Edit 家族/Grep/Glob/LS/LSP/Notebook/
///   ReadManyFiles）：扫 `file_path`/`path`/`notebook_path`/`paths`。
///
/// MCP 工具（`mcp__*`）不在此列——参数 schema 形态未知，强扫只会误报。
pub fn guard_hit(tool_name: &str, args: &serde_json::Value) -> Option<&'static str> {
    if !enabled() || args.is_null() {
        return None;
    }
    let tool_name = crate::core::tools::constants::resolve_registered_tool_name(tool_name);
    if tool_name == "Bash" {
        if let Some(command) = args.get("command").and_then(|v| v.as_str()) {
            return command_hit(command);
        }
        return None;
    }
    if tool_name.starts_with("mcp__") {
        return None;
    }
    for path in path_args(args) {
        if let Some(kind) = sensitive_path(&path) {
            return Some(kind);
        }
    }
    None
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
}
