# 第 2 章 配置、多模态与视觉

> 状态：2026-12-19 由「模型配置与 Claude Code 配置复用」与「图片附件与视觉辅助」合并整理。
> 配置项以当前源码与 `/provider doctor` 输出为准；模型 ID 应使用所连接服务实际提供的 ID。

## 2.1 模型配置与外部配置复用

本文说明当前实现支持的配置方式。模型 ID 应使用所连接服务实际提供的 ID。

### Bash 沙箱设置

用户 `~/.star/user-settings.json` 或项目 `.star/settings.json` 可配置 `"sandbox": {"enabled": true}`，项目层优先；TUI 的 `/sandbox on|off|status` 修改当前会话开关，不写磁盘。默认关闭。Linux/macOS 走原生 Bash 包装；失败不自动无沙箱重试，Windows 原生 PowerShell 暂不支持。当前只支持固定项目策略（项目写入、必要系统读取、禁网），自定义 mode/network/filesystem/OpenSandbox 配置明确报错，不能假设已生效。详见[安全边界](07-permissions-and-auto-mode.md#72-bash-隔离与敏感文件防护)。

### 主会话模型

在 TUI 输入框中执行：

```text
/model list
/model <model-id>
/model <known-provider-id>/<model-id>
/provider doctor
```

`/model` 不带参数打开模型选择器。带 provider 前缀时，该前缀必须是已知的内建或自定义 provider；不认识的前缀会作为完整模型 ID 保留。`/provider doctor` 可检查模型、地址、凭据的配置来源，凭据不会完整显示。

启动参数 `--model` 直接使用模型字符串，不经过 TUI `/model` 的 provider 前缀拆分。

### 不同团队成员使用不同模型

先确认当前 provider 可用的模型 ID，再创建自定义代理：

```text
/agents create scout --description "代码检索" --model "<fast-model-id>"
/agents create reviewer --description "代码审查" --model "<strong-model-id>"
/agents team run --agents scout,reviewer --parallelism 2 分析项目
```

修改已有定义或恢复模型继承：

```text
/agents edit reviewer --model "<model-id>"
/agents edit reviewer --clear-model
```

自定义代理的 `model` 是实际模型 ID，连接地址、凭据和 provider 继承其父级 client。该字段不会解析 provider 前缀或 `sonnet`、`haiku`、`inherit` 等特殊含义；如需继承，省略该字段或使用 `--clear-model`。

内置 Agent 工具的 Explore 当前没有独立模型配置入口，使用 runner 创建时保存的 client。配置自定义团队成员不会替换内置 Explore；`ANTHROPIC_DEFAULT_HAIKU_MODEL` 也不会自动把 Explore 分配给 Haiku。主模型运行时切换后，既存 runner 是否同步更新没有保证。

### 复用 Claude Code settings

启动时会读取并合并以下配置，后者优先；`env` 按键覆盖：

1. `~/.claude/settings.json`；设置 `CLAUDE_CONFIG_DIR` 时改读该目录下的 `settings.json`。
2. 项目 `.claude/settings.json`。
3. 项目 `.claude/settings.local.json`。

项目配置向上查找到最近的 Git 根目录。外部配置首次加载后缓存，修改后需要重启 StarCode。

例如，现有 Claude Code 配置可以采用以下结构；尖括号内容均需替换：

```json
{
  "model": "sonnet",
  "env": {
    "ANTHROPIC_BASE_URL": "https://<gateway-host>",
    "ANTHROPIC_AUTH_TOKEN": "<token>",
    "ANTHROPIC_DEFAULT_SONNET_MODEL": "<main-model-id>",
    "ANTHROPIC_DEFAULT_OPUS_MODEL": "<strong-model-id>",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "<fast-model-id>"
  }
}
```

当前兼容层读取模型和连接字段，不会将 Claude settings 的整个 `env` 注入进程。第三方服务须提供 Anthropic 兼容接口；变量名本身不会将 OpenAI Chat 接口转换为 Anthropic 接口。只有 Claude 配置能解析出模型时，才会采纳该连接配置；仅配置地址或凭据不够。

Claude settings 顶层 `model` 优先于该文件的 `env.ANTHROPIC_MODEL`。顶层 `sonnet`、`opus`、`haiku` 及其 `[1m]` 后缀可通过 `ANTHROPIC_DEFAULT_*_MODEL` 展开为实际模型 ID。`env.ANTHROPIC_MODEL`、CLI `--model`、TUI `/model` 和自定义代理的 `model` 不走这条档位展开路径，应填写实际 ID。

### 复用 shell 环境变量

现有进程环境中的这些变量会被读取：

- `ANTHROPIC_MODEL`
- `ANTHROPIC_BASE_URL`
- `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_API_KEY`
- `ANTHROPIC_SMALL_FAST_MODEL`

仅在 shell 中导出 `ANTHROPIC_DEFAULT_OPUS_MODEL`、`ANTHROPIC_DEFAULT_SONNET_MODEL`、`ANTHROPIC_DEFAULT_HAIKU_MODEL` 不会启用上述文件配置中的档位展开。可直接将 `ANTHROPIC_MODEL` 设为实际模型 ID。

主模型解析时，session / CLI / `STAR_MODEL` / `ANTHROPIC_MODEL` / provider store 都优先于外部 Claude 配置。地址也会优先采用 CLI、`STAR_BASE_URL`、`ANTHROPIC_BASE_URL` 和选中 provider 的配置。凭据存在 provider 专属变量优先分支，不能笼统认为 `STAR_API_KEY` 总优先；Claude provider 的环境凭据优先取 `ANTHROPIC_AUTH_TOKEN`，再取 `ANTHROPIC_API_KEY`。

如果复用后结果与预期不同，先执行 `/provider doctor` 核对实际来源；不要仅根据某份 settings 文件判断最终配置。

## 2.2 图片附件与视觉辅助

主输入框支持 Ctrl+V；终端截获该组合键时可用 Ctrl+Alt+V。剪贴板图片显示为 `[Image #N]`，提交时作为真实图像内容发送，而非本地 Markdown 路径。

- 支持 PNG/JPEG。剪贴板图片先缩放到最长边 2000 像素，编码后最多 5 MiB；每条消息最多 8 张。
- 删除输入框里的图片占位符即可取消附加。普通 Markdown 图片路径不会触发文件读取或上传。
- 图片内容随会话历史保存。撤回成功和失败回合重发都保留附件，不依赖原剪贴板临时文件。
- 读取失败、离线、未选模型或图片与命令混用时保留草稿。
- 在确认卡中粘贴图片，会将图片存入主输入草稿并提示；回答确认卡后再作为普通消息发送，确认答案本身仍是文本。

### 原生视觉模型

OpenAI Chat Completions 使用 `image_url` 数据 URI，Anthropic Messages 使用 Base64 `image` 块。模型是否接受图像由所选 provider/model 决定。没有视觉辅助配置时按原生多模态发送；不支持的模型通常会拒绝请求，此时可切换视觉模型重发。

### 纯文本模型

显式配置 `STAR_VISION_BRIDGE`，值为 JSON 对象：键是精确的 `provider-id/model-id`，值是**同一 provider、同一端点**上可接收图像的模型 ID。例如：

```bash
export STAR_VISION_BRIDGE='{"local/text-model":"vision-model"}'
```

也可以放在已有 settings 的 `env` 对象内。未提供 provider ID 时使用 `default/model-id`。模型名包含 `/` 时完整保留，如 `gateway/vendor/text-model`。

匹配该配置后，图片和当前消息的问题先发送给视觉辅助模型；其观察文字会标明来源，再交给纯文本主模型。视觉调用复用当前 provider 的地址和密钥，不会选择新服务。用户应确保所填视觉模型确实支持图片。

视觉请求有 120 秒超时，失败不会清除历史原图；成功描述在 client 内按端点、视觉模型和消息内容缓存，最多 32 条，避免工具循环反复识图。原图仍随历史保留，以支持后续切模型和重试。视觉描述可能遗漏细节，并不等于主模型直接看到了图片，也不是仅做 OCR。

### 模型单价本地覆盖

`/cost`、`/cost-breakdown` 与状态栏的费用估算默认使用内置静态单价表（按模型名子串匹配）。聚合网关、自建代理或新发布模型无法对应到内置规则时，可在 `~/.star/model-pricing.json`（设置 `STAR_CONFIG_DIR` 时为该目录下的 `model-pricing.json`）中覆盖或补充单价，**无需重启**：文件按修改时间热加载，运行中改动会在下一次计价时生效。

```json
{
  "models": {
    "openrouter/anthropic/claude-3.5-sonnet": {
      "input": 3.0,
      "output": 15.0,
      "cache_read": 0.3,
      "cache_write": 3.75
    },
    "my-gateway/qwen-max": { "input": 1.2, "output": 4.8 }
  },
  "aliases": {
    "my-gateway/claude": "claude-3.5-sonnet"
  }
}
```

- 单价单位为 `$ / 1M tokens`。`input`、`output` 必填；`cache_read`、`cache_write` 可省略，省略时按模型名的内置缓存规则推算（如 claude 读 10%、写 125%），未知名称按与 `input` 相同。
- 查找顺序：覆盖文件中的精确模型名 → 去掉 provider 前缀后的模型名（`a/b/c` 依次尝试 `a/b/c`、`b/c`、`c`）→ 别名（解析一跳）→ 内置静态表 → 未知。名称比较不区分大小写。
- 单条非法条目（缺 `input`/`output`、负数、类型错误）被跳过；文件不存在或整体不是合法 JSON 时静默回退内置静态表（调试日志记一行 `[COST]`）。格式与 `settings.json` 一致，允许 `//`、`/* */` 注释与 UTF-8 BOM。
- 未配置单价且不在静态表中的模型不估算金额，`/cost` 显示 `Estimated cost: unavailable` 并列出模型名与该文件路径。

### 流式空闲超时

默认连续 300 秒没有 provider 事件时结束等待；可通过 `STAR_STREAM_IDLE_SECS` 设置正整数秒数。显式设置的 30 秒仍然是 30 秒。此阈值是事件间隔，不是整个回答的总时长。

空闲超时显示为 `Stream Timeout`，与 DNS/连接失败分开。退避重试预算耗尽后保留原始超时原因，不再进入“无法分类的断流”第二套恢复阶梯。提高阈值可以容纳推理或网关缓冲，但不能修复服务端长期无响应。
