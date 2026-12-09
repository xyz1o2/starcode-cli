//! 底部任务面板：目标摘要与可导航任务共用紧凑边框，各自保留标题。
//!
//! 数据刷新和显隐由事件循环驱动；绘制只更新列表滚动记忆，不执行磁盘写入。
//! 布局调用方通过 `preferred_height` 与渲染共用高度约束，避免挤占聊天区域。

use crate::core::tasks::manager::TaskManager;
use crate::core::tasks::models::{TaskNode, TaskPriority, TaskStatus};
use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, List, ListItem, ListState},
    Frame,
};
use tui_textarea::TextArea;

use crate::ui::themes::theme::Theme;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditMode {
    Title,
    Description,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskViewMode {
    All,
    Active,
}

impl std::fmt::Display for TaskViewMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskViewMode::All => write!(f, "All"),
            TaskViewMode::Active => write!(f, "Active"),
        }
    }
}

pub struct TaskPanel {
    pub is_visible: bool,
    pub manually_hidden: bool, // Track if user manually hid the panel
    pub list_state: ListState,
    pub task_manager: TaskManager,
    pub editing_task_id: Option<String>,
    pub edit_mode: EditMode,
    pub edit_input: TextArea<'static>,
    pub view_mode: TaskViewMode,
    pub auto_hide_at: Option<std::time::Instant>, // When to auto-hide after all tasks complete
    /// 一次性修改信号：下一次自动显示检查后消费，不能让旧修改反复重开面板。
    pub tasks_modified_since_load: bool,
    /// 用户自己动过这份清单（面板按键写盘，或手动按 Ctrl+T 打开）。
    ///
    /// 只有这类清单在 agent 停下后仍算"活跃"；agent 写下的残留项在回合结束后
    /// 一律视为过期，5 秒后收起——否则模型收尾没标完的 pending 会让框一直挂着。
    pub user_edited_since_load: bool,
    /// 仅在 agent 从 idle 进入新回合时允许重新自动显示，普通 tick 不重复触发。
    was_agent_active: bool,
    /// 上次装载数据时文件的 mtime。渲染每帧比对一次，发现文件更新就自动 reload。
    pub last_loaded_mtime: Option<std::time::SystemTime>,
    /// 项目级 active 目标（`.star/goals.json`）。面板首段显示目标标题和百分比，
    /// `/goal progress` 落盘后由 1Hz tick 的 mtime 自愈刷新。
    pub active_goals: Vec<crate::core::goal_tracking::Goal>,
    pub last_goals_mtime: Option<std::time::SystemTime>,
    /// 上次读写的清单文件。会话切换会换文件（`tasks_<session>.json`），
    /// 只比 mtime 认不出这种切换，会把上一个会话的清单留在面板上。
    pub last_loaded_path: Option<std::path::PathBuf>,
}

use std::path::PathBuf;

impl Default for TaskPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskPanel {
    pub fn new() -> Self {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let path = TaskManager::current_task_file(&workspace);

        let mtime = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());
        let task_manager =
            TaskManager::load_from_file(&path).unwrap_or_else(|_| TaskManager::new());

        let (active_goals, last_goals_mtime) =
            Self::load_active_goals_from(&Self::goals_file_for_workspace(&workspace));

        Self {
            is_visible: false,
            manually_hidden: false,
            list_state: ListState::default(),
            task_manager,
            editing_task_id: None,
            edit_mode: EditMode::Title,
            edit_input: TextArea::default(),
            view_mode: TaskViewMode::All,
            auto_hide_at: None,
            tasks_modified_since_load: false,
            user_edited_since_load: false,
            was_agent_active: false,
            last_loaded_mtime: mtime,
            active_goals,
            last_goals_mtime,
            last_loaded_path: Some(path),
        }
    }

    /// 项目级 goal 文件。与 `commands::parity::goal_manager` 的存储同源
    /// （`.star/goals.json`，`Vec<Goal>`）——命令写一笔，面板读一份。
    pub fn goals_file_for_workspace(workspace: &std::path::Path) -> PathBuf {
        crate::core::goal_tracking::persistence::project_goals_path(workspace)
    }

    /// 只留 InProgress 的目标：`/goal done` 或 progress≥100 之后 goal 自动从
    /// 面板退场。新建的排前面（与 `/goal list` 一致），文件不存在或解析失败
    /// 返回空列表。
    fn load_active_goals_from(
        path: &std::path::Path,
    ) -> (
        Vec<crate::core::goal_tracking::Goal>,
        Option<std::time::SystemTime>,
    ) {
        use crate::core::goal_tracking::GoalStatus;
        let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let goals: Vec<crate::core::goal_tracking::Goal> = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut goals: Vec<_> = goals
            .into_iter()
            .filter(|g| g.status == GoalStatus::InProgress)
            .collect();
        goals.sort_by_key(|g| -g.created_at);
        (goals, mtime)
    }

    fn save(&mut self) {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let path = TaskManager::current_task_file(&workspace);
        if self.task_manager.save_to_file(&path).is_ok() {
            // 自己写完要记下 mtime，否则下一帧的自愈检查会把刚写的文件
            // 当成"别人更新过"再无谓地 reload 一遍。
            self.last_loaded_mtime = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok());
            self.last_loaded_path = Some(path);
        }
        // `save()` 只有面板按键（增删改、勾选、移动）会走，agent 的 TodoWrite /
        // TaskUpdate 直接写文件不经过这里。所以这是"用户自己在管这份清单"的
        // 权威信号：idle 时不能被 5 秒计时自动收走。
        self.user_edited_since_load = true;
        self.tasks_modified_since_load = true;
    }

    pub fn reload(&mut self) {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let path = TaskManager::current_task_file(&workspace);
        let path_changed = self.last_loaded_path.as_deref() != Some(path.as_path());
        match TaskManager::load_from_file(&path) {
            Ok(manager) => self.task_manager = manager,
            // 切到新会话时文件可能还不存在：必须清空，否则上一个会话的清单会留在面板上
            Err(_) if path_changed => self.task_manager = TaskManager::new(),
            Err(_) => {}
        }
        self.last_loaded_mtime = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());
        self.last_loaded_path = Some(path);
    }

    /// 渲染每帧调用：磁盘上的清单比内存里新就 reload。
    ///
    /// `reload()` 只在 `StreamMessage::ToolResult`、`/tasks`、面板按键等少数
    /// 路径上触发；用户在 TodoWrite 执行中途按 Esc 打断、或别的进程改了文件，
    /// 面板没人通知，就会一直显示旧清单（"更新不及时"）。这里按 mtime 自愈，
    /// 一次 `stat` 的开销可以忽略。编辑中不 reload，否则正在改的行会被冲掉。
    pub fn reload_if_stale(&mut self) {
        // goal 段与任务编辑互不相干，编辑锁只挡任务清单，goal 进度照常刷新
        self.reload_goals();
        if self.editing_task_id.is_some() {
            return;
        }
        let path = TaskManager::current_task_file(
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        );
        if self.last_loaded_path.as_deref() != Some(path.as_path()) {
            self.reload();
            return;
        }
        let Some(mtime) = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
        else {
            return;
        };
        if self.last_loaded_mtime != Some(mtime) {
            self.reload();
        }
    }

    /// goals.json 的 mtime 自愈：`/goal progress` 直接落盘、不经过任何 UI
    /// 通知路径，靠 1Hz tick 走这里拿到最新进度（与任务清单同一套机制）。
    fn reload_goals(&mut self) {
        let path = Self::goals_file_for_workspace(
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        );
        let Some(mtime) = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
        else {
            // 文件被删掉了：清空面板段落，别让旧进度挂着
            if self.last_goals_mtime.is_some() || !self.active_goals.is_empty() {
                self.active_goals.clear();
                self.last_goals_mtime = None;
            }
            return;
        };
        if self.last_goals_mtime != Some(mtime) {
            let (goals, goal_mtime) = Self::load_active_goals_from(&path);
            self.active_goals = goals;
            self.last_goals_mtime = goal_mtime;
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing_task_id.is_some()
    }

    pub fn enter_edit_mode(&mut self, mode: EditMode) {
        if let Some(id) = self.get_selected_task_id() {
            if let Some(task) = self.task_manager.graph.nodes.get(&id) {
                self.editing_task_id = Some(id.clone());
                self.edit_mode = mode.clone();

                let content = match mode {
                    EditMode::Title => vec![task.title.clone()],
                    EditMode::Description => {
                        if let Some(desc) = &task.description {
                            desc.lines().map(|s| s.to_string()).collect()
                        } else {
                            vec![String::new()]
                        }
                    }
                };

                self.edit_input = TextArea::from(content);

                let title = match mode {
                    EditMode::Title => " Edit Task Title ",
                    EditMode::Description => " Edit Task Description (Ctrl+Enter to save) ",
                };

                self.edit_input.set_block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .title(title)
                        .border_style(
                            Style::default()
                                .fg(crate::ui::themes::ThemeManager::current_theme().input_border),
                        ),
                );
                self.edit_input.set_cursor_line_style(Style::default());
            }
        }
    }

    pub fn cancel_edit(&mut self) {
        self.editing_task_id = None;
        self.edit_input = TextArea::default();
    }

    pub fn submit_edit(&mut self) {
        if let Some(id) = &self.editing_task_id {
            match self.edit_mode {
                EditMode::Title => {
                    let new_title = self.edit_input.lines().first().cloned().unwrap_or_default();
                    if !new_title.trim().is_empty() {
                        if let Some(task) = self.task_manager.graph.nodes.get_mut(id) {
                            task.title = new_title;
                        }
                        self.save();
                    }
                }
                EditMode::Description => {
                    let lines = self.edit_input.lines();
                    let new_desc = lines.join("\n");
                    if let Some(task) = self.task_manager.graph.nodes.get_mut(id) {
                        task.description = Some(new_desc);
                    }
                    self.save();
                }
            }
        }
        self.cancel_edit();
    }

    pub fn handle_edit_input(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Enter => {
                // If description, Enter adds new line unless Ctrl is pressed
                match self.edit_mode {
                    EditMode::Title => {
                        self.submit_edit();
                        true
                    }
                    EditMode::Description => {
                        if key
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL)
                        {
                            self.submit_edit();
                            true
                        } else {
                            self.edit_input.input(key);
                            true
                        }
                    }
                }
            }
            KeyCode::Esc => {
                self.cancel_edit();
                true
            }
            _ => {
                self.edit_input.input(key);
                true
            }
        }
    }

    pub fn toggle_priority(&mut self) {
        if let Some(id) = self.get_selected_task_id() {
            if let Some(task) = self.task_manager.graph.nodes.get_mut(&id) {
                task.priority = match task.priority {
                    TaskPriority::Low => TaskPriority::Medium,
                    TaskPriority::Medium => TaskPriority::High,
                    TaskPriority::High => TaskPriority::Low,
                };
            }
            self.save();
        }
    }

    pub fn toggle_status(&mut self) {
        if let Some(id) = self.get_selected_task_id() {
            if let Some(task) = self.task_manager.graph.nodes.get_mut(&id) {
                toggle_task_status(task);
            }
            self.save();
        }
    }

    pub fn skip_task(&mut self) {
        if let Some(id) = self.get_selected_task_id() {
            if let Some(task) = self.task_manager.graph.nodes.get_mut(&id) {
                task.status = TaskStatus::Skipped;
                task.updated_at = Utc::now();
            }
            self.save();
        }
    }
}

/// 手动勾选完成/重开：`status` 和 `completed_at` 必须一起动。
///
/// 抽成自由函数是因为 `toggle_status` 末尾的 `save()` 会写 cwd 下的真实
/// `.star/tasks.json`，单元测试走过去就把开发者的清单覆盖了；纯逻辑放这里，
/// 测试不用落盘也能验。
fn toggle_task_status(task: &mut TaskNode) {
    // completed_at 不盖章，面板的 30s TTL（`is_completed_expired`）永远判
    // false，项赖在清单最前下不去——就是"Todo 有残留"；反向把已完成项
    // 重新打开时不清掉旧章，它又会被 TTL 当已完成项直接从清单里删掉。
    match task.status {
        TaskStatus::Completed => {
            task.status = TaskStatus::Pending;
            task.completed_at = None;
        }
        _ => {
            task.status = TaskStatus::Completed;
            task.completed_at = Some(Utc::now());
        }
    }
    task.updated_at = Utc::now();
}

impl TaskPanel {
    pub fn toggle_visibility(&mut self) {
        self.is_visible = !self.is_visible;
        self.manually_hidden = !self.is_visible;
        // Also cancel edit if hiding
        if !self.is_visible {
            self.cancel_edit();
            // Reset selection when hiding to avoid stale state
            self.list_state.select(None);
        } else {
            // Reset selection when showing to avoid stale index
            self.list_state.select(None);
            // 用户明确按 Ctrl+T 打开：即使 agent 早已停下、清单只剩残留项，
            // 也不能 5 秒后自己收走。
            self.user_edited_since_load = true;
        }
    }

    /// 仅在任务修改或新回合开始时自动显示；启动加载与普通 tick 不触发。
    ///
    /// idle 下残留的 InProgress 仍允许延迟收起，但旧修改不能在下一 tick 把它
    /// 重开。即使当前已显示或被手动隐藏，也要消费信号和活动边沿，避免延后重放。
    pub fn auto_show_if_needed(&mut self, agent_active: bool) {
        let tasks_modified = std::mem::take(&mut self.tasks_modified_since_load);
        let activity_started = agent_active && !self.was_agent_active;
        self.was_agent_active = agent_active;
        let has_unfinished = self.task_manager.graph.nodes.values().any(|n| {
            matches!(
                n.status,
                TaskStatus::Pending | TaskStatus::InProgress | TaskStatus::Blocked
            )
        });

        if !has_unfinished {
            self.manually_hidden = false;
            return;
        }
        if (tasks_modified || activity_started) && !self.is_visible && !self.manually_hidden {
            self.is_visible = true;
            // 新事件重开面板时才重置计时；同一批任务收尾期间不能每 tick 续期。
            self.auto_hide_at = None;
        }
    }

    /// 记录本次任务修改；多个写者通知可合并，自动显示检查只消费一次。
    ///
    /// 走这条路径的是 agent 的 TodoWrite / TaskUpdate：清单重新回到 agent 手里，
    /// 用户侧的"我在管这份清单"标记作废，回合结束后残留项按过期处理。
    pub fn mark_modified(&mut self) {
        self.tasks_modified_since_load = true;
        self.user_edited_since_load = false;
    }

    /// Check if we should auto-hide (all tasks completed, 5s delay)
    ///
    /// `agent_active` = agent 正在跑（`ChatState::is_processing`）。未完成项只有在
    /// agent 真在跑、或用户自己动过清单时才算"活跃"——模型收尾经常不把最后几项
    /// 标 completed，纯按数据状态判断的话这些残留会让 5 秒计时器永远启动不了，
    /// 面板一直挂在输入框上方不收起。判定标准和面板 spinner 一致
    /// （`render_task_panel_mut` 的 `agent_active`），两处都由 turn 生命周期驱动
    /// 而不是数据状态驱动（对标 CCB issue #58297 的 v2.1.141 修复）。
    pub fn check_auto_hide(&mut self, agent_active: bool) {
        // active goal 常驻面板：目标循环一跑几小时是常态，5 秒收起计时
        // 不该把 goal 进度条一起收走。手动隐藏不受影响（is_visible=false）。
        let has_unfinished = self.task_manager.graph.nodes.values().any(|n| {
            matches!(
                n.status,
                TaskStatus::Pending | TaskStatus::InProgress | TaskStatus::Blocked
            )
        });
        let has_active = !self.active_goals.is_empty()
            || (has_unfinished && (agent_active || self.user_edited_since_load));

        if has_active {
            self.auto_hide_at = None;
        } else if self.is_visible {
            // All tasks done (or the list was cleared entirely — TodoWrite with
            // all-completed wipes the graph): start auto-hide timer.
            // 之前 `!nodes.is_empty()` 的前置条件让"清空后的空清单"永远
            // 触发不了收起，框就一直挂在输入框上方。
            if self.auto_hide_at.is_none() {
                self.auto_hide_at = Some(std::time::Instant::now());
            }
        }

        // Auto-hide after 5 seconds; an empty list collapses immediately
        if let Some(hide_at) = self.auto_hide_at {
            let is_empty = self.task_manager.graph.nodes.is_empty();
            let elapsed_long_enough = hide_at.elapsed() >= std::time::Duration::from_secs(5);
            if is_empty || elapsed_long_enough {
                self.is_visible = false;
                self.auto_hide_at = None;
            }
        }
    }

    /// Get compact task summary for status line
    pub fn get_summary(&self) -> Option<String> {
        let total = self.task_manager.graph.nodes.len();
        if total == 0 {
            return None;
        }

        let completed = self
            .task_manager
            .graph
            .nodes
            .values()
            .filter(|n| n.status == TaskStatus::Completed)
            .count();
        let in_progress = self
            .task_manager
            .graph
            .nodes
            .values()
            .filter(|n| n.status == TaskStatus::InProgress)
            .count();
        let pending = self
            .task_manager
            .graph
            .nodes
            .values()
            .filter(|n| n.status == TaskStatus::Pending)
            .count();

        if in_progress > 0 {
            Some(format!(
                "{} tasks ({} active, {} done)",
                total, in_progress, completed
            ))
        } else if pending > 0 {
            Some(format!(
                "{} tasks ({} pending, {} done)",
                total, pending, completed
            ))
        } else {
            Some(format!("{} tasks (all done)", total))
        }
    }

    pub fn cycle_view_mode(&mut self) {
        self.view_mode = match self.view_mode {
            TaskViewMode::All => TaskViewMode::Active,
            TaskViewMode::Active => TaskViewMode::All,
        };
        // 选择索引仍保留完整目标段偏移，目标摘要本身不可导航。
        let selected = (!self.flatten_tasks().is_empty()).then_some(self.active_goals.len());
        self.list_state.select(selected);
    }

    /// 外边框加可见内容，不再为重复的 Next 提示预留空行。
    /// 混合清单最多显示三条目标，整个面板最多八行。
    pub fn preferred_height(&self) -> u16 {
        let tasks = self.flatten_tasks().len();
        let goals = self.active_goals.len();
        let content_rows = if goals > 0 && tasks > 0 {
            goals.min(3) + 1 + tasks
        } else {
            goals + tasks
        };
        (content_rows.saturating_add(2)).clamp(3, 8) as u16
    }

    pub fn next(&mut self) {
        let flat = self.flatten_tasks();
        let offset = self.active_goals.len();
        let selectable = offset + flat.len();
        if flat.is_empty() {
            self.list_state.select(None);
            return;
        }

        let i = match self.list_state.selected() {
            Some(i) => {
                if i < offset || i >= selectable - 1 {
                    offset
                } else {
                    i + 1
                }
            }
            None => offset,
        };
        self.list_state.select(Some(i));
    }

    pub fn previous(&mut self) {
        let flat = self.flatten_tasks();
        let offset = self.active_goals.len();
        let selectable = offset + flat.len();
        if flat.is_empty() {
            self.list_state.select(None);
            return;
        }

        let i = match self.list_state.selected() {
            Some(i) => {
                if i <= offset || i >= selectable {
                    selectable - 1
                } else {
                    i - 1
                }
            }
            None => selectable - 1,
        };
        self.list_state.select(Some(i));
    }

    pub fn get_selected_task_id(&self) -> Option<String> {
        let flat = self.flatten_tasks();
        let offset = self.active_goals.len();
        self.list_state
            .selected()
            .and_then(|i| (i >= offset).then(|| i - offset))
            .and_then(|i| flat.get(i).map(|(node, _)| node.id.clone()))
    }

    pub fn move_up(&mut self) {
        let id = match self.get_selected_task_id() {
            Some(i) => i,
            None => return,
        };
        let (parent_id, after_id) = {
            let graph = &self.task_manager.graph;
            let node = match graph.nodes.get(&id) {
                Some(n) => n,
                None => return,
            };
            let siblings = if let Some(pid) = &node.parent_id {
                match graph.nodes.get(pid) {
                    Some(p) => &p.children,
                    None => return,
                }
            } else {
                &graph.root_ids
            };

            let idx = match siblings.iter().position(|x| x == &id) {
                Some(i) => i,
                None => return,
            };
            if idx == 0 {
                return;
            } // Can't move up

            let target_after = if idx == 1 {
                None
            } else {
                Some(siblings[idx - 2].clone())
            };
            (node.parent_id.clone(), target_after)
        };

        let _ = self.task_manager.move_task(&id, parent_id, after_id);
        self.save();
    }

    pub fn move_down(&mut self) {
        let id = match self.get_selected_task_id() {
            Some(i) => i,
            None => return,
        };
        let (parent_id, after_id) = {
            let graph = &self.task_manager.graph;
            let node = match graph.nodes.get(&id) {
                Some(n) => n,
                None => return,
            };
            let siblings = if let Some(pid) = &node.parent_id {
                match graph.nodes.get(pid) {
                    Some(p) => &p.children,
                    None => return,
                }
            } else {
                &graph.root_ids
            };

            let idx = match siblings.iter().position(|x| x == &id) {
                Some(i) => i,
                None => return,
            };
            if idx >= siblings.len() - 1 {
                return;
            } // Can't move down

            let target_after = Some(siblings[idx + 1].clone());
            (node.parent_id.clone(), target_after)
        };

        let _ = self.task_manager.move_task(&id, parent_id, after_id);
        self.save();
    }

    pub fn indent(&mut self) {
        let id = match self.get_selected_task_id() {
            Some(i) => i,
            None => return,
        };
        let (new_parent_id, after_id) = {
            let graph = &self.task_manager.graph;
            let node = match graph.nodes.get(&id) {
                Some(n) => n,
                None => return,
            };
            let siblings = if let Some(pid) = &node.parent_id {
                match graph.nodes.get(pid) {
                    Some(p) => &p.children,
                    None => return,
                }
            } else {
                &graph.root_ids
            };

            let idx = match siblings.iter().position(|x| x == &id) {
                Some(i) => i,
                None => return,
            };
            if idx == 0 {
                return;
            } // No sibling above to become parent

            let new_parent_id = siblings[idx - 1].clone();

            // We append to the new parent's children
            let new_parent = match graph.nodes.get(&new_parent_id) {
                Some(n) => n,
                None => return,
            };
            let target_after = new_parent.children.last().cloned();

            (Some(new_parent_id), target_after)
        };

        let _ = self.task_manager.move_task(&id, new_parent_id, after_id);
        self.save();
    }

    pub fn outdent(&mut self) {
        let id = match self.get_selected_task_id() {
            Some(i) => i,
            None => return,
        };
        let (new_parent_id, after_id) = {
            let graph = &self.task_manager.graph;
            let node = match graph.nodes.get(&id) {
                Some(n) => n,
                None => return,
            };

            // If no parent, can't outdent (already root)
            let current_parent_id = match &node.parent_id {
                Some(pid) => pid,
                None => return,
            };

            let current_parent = match graph.nodes.get(current_parent_id) {
                Some(n) => n,
                None => return,
            };

            // New parent is grandparent
            let grandparent_id = current_parent.parent_id.clone();

            // We want to be a sibling AFTER our current parent
            let target_after = Some(current_parent_id.clone());

            (grandparent_id, target_after)
        };

        let _ = self.task_manager.move_task(&id, new_parent_id, after_id);
        self.save();
    }

    pub fn delete_selected(&mut self) {
        if let Some(id) = self.get_selected_task_id() {
            let _ = self.task_manager.delete_task(&id);
            // Adjust selection to previous item
            self.previous();
            self.save();
        }
    }

    pub fn add_new_task(&mut self) {
        let (parent_id, after_id) = if let Some(id) = self.get_selected_task_id() {
            let node = self.task_manager.graph.nodes.get(&id);
            (node.and_then(|n| n.parent_id.clone()), Some(id))
        } else {
            (None, None) // Add to root start if nothing selected? Or end?
        };

        let mut new_task = TaskNode::new("New Task".to_string());
        new_task.parent_id = parent_id.clone();

        let new_id = new_task.id.clone();

        if self.task_manager.add_task(new_task).is_ok() {
            // If we wanted it at a specific position
            if let Some(after) = after_id {
                let _ = self.task_manager.move_task(&new_id, parent_id, Some(after));
            } else if parent_id.is_none() {
                // If adding to root and nothing selected, maybe add to end (default)?
                // Or if we want it at start, use move_task(id, None, None).
            }

            // Select the new task?
            // Need to find where it ended up.
            // For now user can navigate to it.
            self.save();
        }
    }

    // Helper to flatten tree for display (DFS)
    pub fn flatten_tasks(&self) -> Vec<(&TaskNode, String)> {
        let mut result = Vec::new();
        // 根节点按 CCB 优先级重排；子树跟着父节点走，深度序不变
        let root_ids = self.sorted_root_ids();
        for (i, root_id) in root_ids.iter().enumerate() {
            let is_last = i == root_ids.len() - 1;
            // For roots, we start with empty prefix?
            // Or we treat them as children of an invisible root?
            // If we treat them as children, we get "├ " or "└ " at start.
            self.collect_nodes(root_id, "", is_last, &mut result);
        }
        result
    }

    /// 根节点优先级排序，对标 CCB `TaskListV2` 的 prioritized 列表：
    /// 最近完成(≤30s) → 进行中 → 未阻塞 pending → 已阻塞 → 更早完成。
    ///
    /// 只在 `root_ids` 层面重排，子节点跟着父节点走（`collect_nodes` 的深度
    /// 序不变），不然树的缩进结构会被打散。组内保持 root_ids 原序——CCB 用
    /// `byIdAsc`，id 是创建序，和我们的 root_ids 顺序等价，不必再解析 id。
    /// `sort_by_key` 是稳定排序，同优先级的条目不会来回跳。
    fn sorted_root_ids(&self) -> Vec<String> {
        let mut ids = self.task_manager.graph.root_ids.clone();
        ids.sort_by_key(|id| {
            self.task_manager
                .graph
                .nodes
                .get(id)
                .map(|n| self.priority_rank(n))
                .unwrap_or(u8::MAX)
        });
        ids
    }

    fn priority_rank(&self, node: &TaskNode) -> u8 {
        match node.status {
            // 最近完成排最前，让用户看到刚做完的；超过 30s 的落回末尾
            TaskStatus::Completed if !Self::is_completed_expired(node) => 0,
            TaskStatus::InProgress => 1,
            TaskStatus::Pending if !self.has_unresolved_dependency(node) => 2,
            TaskStatus::Pending | TaskStatus::Blocked => 3,
            TaskStatus::Completed | TaskStatus::Skipped => 4,
        }
    }

    /// 是否还有未完成的依赖（对标 CCB `blockedBy.some(id => unresolved.has(id))`）。
    /// 依赖条目不存在（`None`）按未解决算，和行渲染里的 `> blocked by` 判定一致。
    fn has_unresolved_dependency(&self, node: &TaskNode) -> bool {
        node.dependencies.iter().any(|dep_id| {
            self.task_manager
                .graph
                .nodes
                .get(dep_id)
                .map(|n| n.status != TaskStatus::Completed)
                .unwrap_or(true)
        })
    }

    fn has_visible_descendant(&self, id: &str) -> bool {
        if let Some(node) = self.task_manager.graph.nodes.get(id) {
            for child_id in &node.children {
                if let Some(child) = self.task_manager.graph.nodes.get(child_id) {
                    // Skip expired completed tasks
                    if Self::is_completed_expired(child) {
                        continue;
                    }
                    // Check child itself
                    let is_child_visible = match self.view_mode {
                        TaskViewMode::All => true,
                        TaskViewMode::Active => matches!(
                            child.status,
                            TaskStatus::Pending | TaskStatus::InProgress | TaskStatus::Blocked
                        ),
                    };
                    if is_child_visible {
                        return true;
                    }
                    // Recursively check
                    if self.has_visible_descendant(child_id) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// 对标 Claude Code: completed 任务保留 30s 后自动从 UI 清除
    const COMPLETED_TTL_SECS: i64 = 30;

    fn is_completed_expired(node: &TaskNode) -> bool {
        if let Some(completed_at) = node.completed_at {
            let elapsed = chrono::Utc::now().signed_duration_since(completed_at);
            elapsed.num_seconds() > Self::COMPLETED_TTL_SECS
        } else {
            false
        }
    }

    fn collect_nodes<'a>(
        &'a self,
        id: &str,
        prefix: &str,
        is_last: bool,
        result: &mut Vec<(&'a TaskNode, String)>,
    ) {
        if let Some(node) = self.task_manager.graph.nodes.get(id) {
            // 30s TTL: completed/skipped tasks older than 30s are hidden
            if Self::is_completed_expired(node) {
                return;
            }

            // Visibility Check
            let is_self_visible = match self.view_mode {
                TaskViewMode::All => true,
                TaskViewMode::Active => matches!(
                    node.status,
                    TaskStatus::Pending | TaskStatus::InProgress | TaskStatus::Blocked
                ),
            };

            let show_node = is_self_visible || self.has_visible_descendant(id);

            if !show_node {
                return;
            }

            // 对标 Claude Code TaskListV2：不用 ├/└ 树线，子任务按层级缩进 2 空格
            let _ = is_last;
            let current_prefix = prefix.to_string();

            result.push((node, current_prefix));

            let child_prefix = format!("{}  ", prefix);

            // We need to know which children are actually going to be shown to determine is_last for them
            // This is getting complicated for tree lines.
            // Simplified approach: Iterate all children, collect those that SHOULD show, then render them.

            let visible_children: Vec<&String> = node
                .children
                .iter()
                .filter(|cid| {
                    if let Some(c) = self.task_manager.graph.nodes.get(*cid) {
                        // Skip expired completed tasks
                        if Self::is_completed_expired(c) {
                            return false;
                        }
                        let c_visible = match self.view_mode {
                            TaskViewMode::All => true,
                            TaskViewMode::Active => matches!(
                                c.status,
                                TaskStatus::Pending | TaskStatus::InProgress | TaskStatus::Blocked
                            ),
                        };
                        c_visible || self.has_visible_descendant(cid)
                    } else {
                        false
                    }
                })
                .collect();

            for (i, child_id) in visible_children.iter().enumerate() {
                let is_last_child = i == visible_children.len() - 1;
                self.collect_nodes(child_id, &child_prefix, is_last_child, result);
            }
        }
    }
}

// Revised signature for rendering with mutable state
pub fn render_task_panel_mut(
    f: &mut Frame,
    area: Rect,
    panel: &mut TaskPanel,
    theme: &Theme,
    animation_tick: u64,
    agent_active: bool,
) {
    if !panel.is_visible {
        return;
    }

    // Safety: skip rendering if area is too small
    if area.height < 3 || area.width < 4 {
        return;
    }

    // Clear the area to prevent ghosting from underlying content
    f.render_widget(Clear, area);

    let flat_tasks = panel.flatten_tasks();

    // 对标 CCB TaskListV2 standalone 头："<N> tasks (<K> done, <M> in progress, <P> open)"
    // in_progress 计数只在 >0 时出现，和参考实现一致
    //
    // 计数只统计**实际渲染出来的行**（`flatten_tasks` 已按 30s TTL 过滤掉过期
    // 的已完成项）。按整个 graph 计数会出现头部写 "3 · 1 done" 却只画 2 行。
    let mut total = 0usize;
    let mut completed = 0usize;
    let mut pending = 0usize;
    let mut in_progress = 0usize;
    for (node, _) in &flat_tasks {
        total += 1;
        match node.status {
            TaskStatus::Pending => pending += 1,
            TaskStatus::InProgress => in_progress += 1,
            TaskStatus::Completed => completed += 1,
            // Blocked/Skipped 既未完成也非进行中，清单里也用 pending 的 ▫ 图标，
            // 必须计入 open。否则头部 N > done + in_progress + open，数字对不上
            // （3 项 1 阻塞时显示 "3 tasks (0 done, 0 in progress, 2 open)"）。
            TaskStatus::Blocked | TaskStatus::Skipped => pending += 1,
        }
    }

    let task_items: Vec<ListItem> = if flat_tasks.is_empty() && panel.active_goals.is_empty() {
        let label = if panel.view_mode == TaskViewMode::Active {
            "No active tasks. Use Ctrl+N to add or /task add."
        } else {
            "No tasks. Use Ctrl+N to add or /task add."
        };
        vec![ListItem::new(Line::from(Span::styled(
            label.to_string(),
            Style::default().fg(theme.subtle),
        )))]
    } else {
        flat_tasks
            .iter()
            .map(|(node, prefix)| {
                // 对标 Claude Code TaskListV2::getTaskIcon —— figures.tick / squareSmallFilled / squareSmall
                // Spinner 帧：对标 Claude Code spinner 动画 (dots variant)。只在 agent
                // 真的在跑时转——agent 已经停了还留着 in_progress 项转圈，看起来像
                // 卡住了（模型经常不在收尾时把最后一项标完成）。停着的时候用静止的
                // ●，和状态行的 spinner 同一套字符。
                const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let spinner_frame = if agent_active {
                    SPINNER_FRAMES[(animation_tick as usize / 6) % SPINNER_FRAMES.len()]
                } else {
                    "●"
                };

                let (status_icon, icon_color) = match node.status {
                    TaskStatus::Pending => ("▫", None),
                    TaskStatus::InProgress => (spinner_frame, Some(theme.primary)),
                    TaskStatus::Completed => ("", Some(theme.success)),
                    TaskStatus::Blocked => ("▫", Some(theme.error)),
                    TaskStatus::Skipped => ("▫", Some(theme.inactive)),
                };

                // 对标 TaskItem 文本样式：完成 = 删除线 + 暗色；进行中 = 加粗高亮；阻塞/跳过 = 暗色
                let mut title_style = match node.status {
                    TaskStatus::Pending => Style::default(),
                    TaskStatus::InProgress => Style::default()
                        .fg(theme.primary)
                        .add_modifier(Modifier::BOLD),
                    TaskStatus::Completed => Style::default()
                        .fg(theme.inactive)
                        .add_modifier(Modifier::CROSSED_OUT),
                    TaskStatus::Blocked | TaskStatus::Skipped => {
                        Style::default().fg(theme.inactive)
                    }
                };

                // If high priority, show marker
                if node.priority == TaskPriority::High {
                    title_style = title_style.add_modifier(Modifier::BOLD);
                }

                // 进行中的行显示 activeForm（"Running tests"），其余显示 content（祈使句）。
                // 没有 active_form 时回退到 title。
                let label = if node.status == TaskStatus::InProgress {
                    node.active_form.as_deref().unwrap_or(&node.title)
                } else {
                    &node.title
                };

                let icon_style = match icon_color {
                    Some(color) => Style::default().fg(color),
                    None => Style::default(),
                };

                // 构建任务行：前缀 + 图标 + 标题 + 阻塞信息
                let mut spans = vec![
                    Span::styled(prefix.clone(), Style::default()),
                    Span::styled(format!("{} ", status_icon), icon_style),
                    Span::styled(label.to_string(), title_style),
                ];

                // 显示 blocked-by 信息（对标 Claude Code `> blocked by #id1, #id2`）
                if !node.dependencies.is_empty() {
                    let unresolved: Vec<&str> = node
                        .dependencies
                        .iter()
                        .filter(|dep_id| {
                            panel
                                .task_manager
                                .graph
                                .nodes
                                .get(*dep_id)
                                .map(|n| n.status != TaskStatus::Completed)
                                .unwrap_or(true)
                        })
                        .map(|s| s.as_str())
                        .collect();
                    if !unresolved.is_empty() {
                        spans.push(Span::styled(
                            format!(" > blocked by {}", unresolved.join(", ")),
                            Style::default().fg(theme.error),
                        ));
                    }
                }

                ListItem::new(Line::from(spans))
            })
            .collect()
    };
    let task_title =
        crate::core::i18n::t1("ui.tasks.header").replace("{count}", &total.to_string());
    let summary = crate::core::i18n::t1("ui.tasks.summary")
        .replace("{done}", &completed.to_string())
        .replace("{active}", &in_progress.to_string())
        .replace("{open}", &pending.to_string());
    let goal_count = panel.active_goals.len();
    let goal_title =
        crate::core::i18n::t1("ui.tasks.goals_header").replace("{count}", &goal_count.to_string());
    let has_tasks = !flat_tasks.is_empty();
    let has_goals = goal_count > 0;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::default().fg(theme.foreground).bg(theme.background))
        .title_style(
            Style::default()
                .fg(theme.primary)
                .add_modifier(Modifier::BOLD),
        )
        .border_style(Style::default().fg(theme.border));
    let inner = block.inner(area);
    let (goals_area, tasks_area, task_header) = section_areas(inner, goal_count, has_tasks);
    let hidden_goals = goal_count.saturating_sub(goals_area.height as usize);
    let goal_title = if hidden_goals > 0 {
        format!("{goal_title} (+{hidden_goals})")
    } else {
        goal_title
    };
    let title_width = inner.width as usize;
    let title = if has_goals && has_tasks && !task_header {
        // 极矮面板合并标题，给两个分区各留一半宽度，不能让 Goals 吃掉 Tasks。
        let left_width = title_width.saturating_sub(3) / 2;
        format!(
            "{} · {}",
            crate::ui::utils::text::truncate_display(&goal_title, left_width),
            crate::ui::utils::text::truncate_display(
                &task_title,
                title_width.saturating_sub(left_width + 3),
            ),
        )
    } else if has_goals {
        goal_title
    } else {
        task_header_title(&task_title, &summary, title_width)
    };
    f.render_widget(block.title(title), area);

    // 目标不进入任务 List：无论列表滚动到哪一项，分区标题和目标摘要都保留。
    let goals = panel
        .active_goals
        .iter()
        .take(goals_area.height as usize)
        .map(|goal| {
            let progress = format!("{:>3}% ", goal.progress.min(100));
            let title = crate::ui::utils::text::truncate_display(
                &goal.title.replace(['\n', '\r'], " "),
                (goals_area.width as usize).saturating_sub(5),
            );
            ListItem::new(Line::from(vec![
                Span::styled(progress, Style::default().fg(theme.primary)),
                Span::styled(title, Style::default().fg(theme.foreground)),
            ]))
        });
    f.render_widget(List::new(goals.collect::<Vec<_>>()), goals_area);

    if task_header {
        let header_area = Rect::new(inner.x, tasks_area.y - 1, inner.width, 1);
        f.render_widget(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(theme.border))
                .title(task_header_title(&task_title, &summary, title_width))
                .title_style(
                    Style::default()
                        .fg(theme.primary)
                        .add_modifier(Modifier::BOLD),
                ),
            header_area,
        );
    }

    let list = List::new(task_items)
        .highlight_style(
            Style::default()
                .bg(theme.selection_bg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ")
        .highlight_spacing(ratatui::widgets::HighlightSpacing::Always);
    // 对外仍以完整目标数偏移任务索引；List 只接收任务本地索引。
    // 只回写滚动记忆，不在 render 中纠正业务选择，避免目标被误编辑。
    let selected = panel
        .list_state
        .selected()
        .and_then(|i| i.checked_sub(goal_count))
        .filter(|i| *i < flat_tasks.len());
    let mut task_state = ListState::default()
        .with_selected(selected)
        .with_offset(panel.list_state.offset());
    f.render_stateful_widget(list, tasks_area, &mut task_state);
    *panel.list_state.offset_mut() = task_state.offset();

    // Render Edit Input Overlay
    if panel.is_editing() {
        let popup_area = match panel.edit_mode {
            EditMode::Title => {
                if area.height > 6 {
                    Layout::default()
                        .direction(Direction::Vertical)
                        .constraints([Constraint::Min(0), Constraint::Length(3)])
                        .split(area)[1]
                } else {
                    area
                }
            }
            EditMode::Description => {
                let v_layout = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Percentage(20),
                        Constraint::Percentage(60),
                        Constraint::Percentage(20),
                    ])
                    .split(area);
                v_layout[1]
            }
        };

        f.render_widget(Clear, popup_area);
        // 只更新临时绘制副本，切主题后编辑框也立即换色。
        let mut edit_input = panel.edit_input.clone();
        let title = match panel.edit_mode {
            EditMode::Title => " Edit Task Title ",
            EditMode::Description => " Edit Task Description (Ctrl+Enter to save) ",
        };
        edit_input.set_block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(title)
                .border_style(Style::default().fg(theme.input_border)),
        );
        edit_input.set_style(Style::default().fg(theme.input_fg).bg(theme.input_bg));
        edit_input.set_cursor_style(Style::default().fg(theme.input_bg).bg(theme.input_fg));
        edit_input
            .set_selection_style(Style::default().fg(theme.foreground).bg(theme.selection_bg));
        f.render_widget(&edit_input, popup_area);
    }
}

/// 内容够高时用分隔线独立标注 Tasks；矮屏先保证任务行，再展示目标摘要。
/// 返回的两个内容区和分隔线标志也是测试使用的实际布局契约。
fn section_areas(inner: Rect, goals: usize, has_tasks: bool) -> (Rect, Rect, bool) {
    let task_header = goals > 0 && has_tasks && inner.height >= 3;
    let goal_rows = if !has_tasks {
        goals.min(inner.height as usize)
    } else if task_header {
        goals.min(3).min(inner.height.saturating_sub(2) as usize)
    } else {
        goals.min(inner.height.saturating_sub(1) as usize)
    } as u16;
    let task_y = inner.y + goal_rows + u16::from(task_header);
    (
        Rect::new(inner.x, inner.y, inner.width, goal_rows),
        Rect::new(
            inner.x,
            task_y,
            inner.width,
            inner.bottom().saturating_sub(task_y),
        ),
        task_header,
    )
}

/// 窄屏优先保住分区名与数量，状态统计只有完整放得下才显示。
fn task_header_title(title: &str, summary: &str, width: usize) -> String {
    let detailed = format!("{title} · {summary}");
    if crate::ui::utils::render::display_width(&detailed) <= width {
        detailed
    } else {
        crate::ui::utils::text::truncate_display(title, width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tasks::models::{TaskNode, TaskStatus};
    use chrono::Utc;

    /// 空的内存面板。`TaskPanel::new()` 会读磁盘上的 `.star/tasks.json`，
    /// 测试不能依赖 cwd（CI 里那个文件可能有内容）。
    fn empty_panel() -> TaskPanel {
        crate::core::i18n::reset_for_tests();
        TaskPanel {
            is_visible: true,
            manually_hidden: false,
            list_state: ListState::default(),
            task_manager: TaskManager::new(),
            editing_task_id: None,
            edit_mode: EditMode::Title,
            edit_input: TextArea::default(),
            view_mode: TaskViewMode::All,
            auto_hide_at: None,
            tasks_modified_since_load: false,
            user_edited_since_load: false,
            was_agent_active: false,
            last_loaded_mtime: None,
            active_goals: Vec::new(),
            last_goals_mtime: None,
            last_loaded_path: None,
        }
    }

    fn goal(
        id: &str,
        title: &str,
        status: crate::core::goal_tracking::GoalStatus,
        progress: u8,
    ) -> crate::core::goal_tracking::Goal {
        use crate::core::goal_tracking::{Goal, GoalPriority};
        Goal {
            id: id.to_string(),
            title: title.to_string(),
            description: None,
            status,
            priority: GoalPriority::Medium,
            created_at: 0,
            updated_at: 0,
            completed_at: None,
            sub_goals: Vec::new(),
            tags: Vec::new(),
            progress,
            parent_id: None,
            deadline: None,
            milestones: Vec::new(),
        }
    }

    /// 加一个根任务，返回 id
    fn add_root(panel: &mut TaskPanel, node: TaskNode) -> String {
        let id = node.id.clone();
        panel.task_manager.graph.root_ids.push(id.clone());
        panel.task_manager.graph.nodes.insert(id.clone(), node);
        id
    }

    fn root_titles_in_order(panel: &TaskPanel) -> Vec<&str> {
        panel
            .sorted_root_ids()
            .iter()
            .map(|id| {
                panel
                    .task_manager
                    .graph
                    .nodes
                    .get(id)
                    .unwrap()
                    .title
                    .as_str()
            })
            .collect()
    }

    // ── A. 优先级排序 ──────────────────────────────────────────────

    #[test]
    fn sorted_root_ids_groups_by_status() {
        // root_ids 故意乱排，验证输出按优先级分组
        let mut panel = empty_panel();
        let mut old = TaskNode::new("old done".into());
        old.status = TaskStatus::Completed;
        old.completed_at = Some(Utc::now() - chrono::Duration::seconds(31));
        let mut running = TaskNode::new("running".into());
        running.status = TaskStatus::InProgress;
        let pending = TaskNode::new("pending".into());
        let mut blocked = TaskNode::new("blocked".into());
        blocked.status = TaskStatus::Blocked;
        let mut fresh = TaskNode::new("fresh done".into());
        fresh.status = TaskStatus::Completed;
        fresh.completed_at = Some(Utc::now());

        add_root(&mut panel, old);
        add_root(&mut panel, running);
        add_root(&mut panel, pending);
        add_root(&mut panel, blocked);
        add_root(&mut panel, fresh);

        assert_eq!(
            root_titles_in_order(&panel),
            vec!["fresh done", "running", "pending", "blocked", "old done"],
        );
    }

    #[test]
    fn sort_is_stable_within_bucket() {
        // 三个同优先级的 pending，组内顺序不能被打散（≈ CCB 的 byIdAsc）
        let mut panel = empty_panel();
        add_root(&mut panel, TaskNode::new("first".into()));
        add_root(&mut panel, TaskNode::new("second".into()));
        add_root(&mut panel, TaskNode::new("third".into()));

        assert_eq!(
            root_titles_in_order(&panel),
            vec!["first", "second", "third"],
        );
    }

    #[test]
    fn sort_keeps_children_attached() {
        // 父节点排序后子节点仍紧跟父节点，缩进前缀不变
        let mut panel = empty_panel();
        let mut parent = TaskNode::new("parent".into());
        let mut child = TaskNode::new("child".into());
        child.parent_id = Some(parent.id.clone());
        parent.children.push(child.id.clone());
        let mut running = TaskNode::new("running".into());
        running.status = TaskStatus::InProgress;

        let child_id = child.id.clone();
        // running 排在 parent 前面（in_progress=1 < pending=2）
        add_root(&mut panel, parent.clone());
        add_root(&mut panel, running);
        panel.task_manager.graph.nodes.insert(child_id, child);

        assert_eq!(root_titles_in_order(&panel), vec!["running", "parent"]);

        let flat = panel.flatten_tasks();
        let titles: Vec<&str> = flat.iter().map(|(n, _)| n.title.as_str()).collect();
        assert_eq!(titles, vec!["running", "parent", "child"]);
        // 子节点缩进 2 空格，没被排序提到别处去
        assert_eq!(flat[2].1, "  ");
    }

    #[test]
    fn sort_respects_30s_recent_completed_window() {
        // 31s 前完成的落回末尾，1s 前完成的排最前
        let mut panel = empty_panel();
        let mut stale = TaskNode::new("stale done".into());
        stale.status = TaskStatus::Completed;
        stale.completed_at = Some(Utc::now() - chrono::Duration::seconds(31));
        let mut running = TaskNode::new("running".into());
        running.status = TaskStatus::InProgress;
        let mut fresh = TaskNode::new("fresh done".into());
        fresh.status = TaskStatus::Completed;
        fresh.completed_at = Some(Utc::now() - chrono::Duration::seconds(1));

        add_root(&mut panel, stale);
        add_root(&mut panel, running);
        add_root(&mut panel, fresh);

        assert_eq!(
            root_titles_in_order(&panel),
            vec!["fresh done", "running", "stale done"],
        );
    }

    #[test]
    fn blocked_pending_ranks_below_unblocked() {
        // 有未完成依赖的 pending 排在无依赖的 pending 后面
        let mut panel = empty_panel();
        let mut blocker = TaskNode::new("blocker".into());
        blocker.status = TaskStatus::InProgress;
        let mut blocked = TaskNode::new("blocked".into());
        blocked.dependencies.push(blocker.id.clone());
        let unblocked = TaskNode::new("unblocked".into());

        add_root(&mut panel, blocked);
        add_root(&mut panel, unblocked);
        add_root(&mut panel, blocker);

        assert_eq!(
            root_titles_in_order(&panel),
            vec!["blocker", "unblocked", "blocked"],
        );
    }

    // ── B. auto-hide 与 agent 活跃判定对齐 ──────────────────────────

    #[test]
    fn auto_hide_starts_when_agent_idle_with_stuck_in_progress() {
        // 模型收尾没把最后一项标完成：agent 停了，这项不该再让面板挂着
        let mut panel = empty_panel();
        let mut stuck = TaskNode::new("left spinning".into());
        stuck.status = TaskStatus::InProgress;
        add_root(&mut panel, stuck);

        panel.is_visible = true;
        panel.check_auto_hide(false);
        assert!(
            panel.auto_hide_at.is_some(),
            "agent 停了，残留 in_progress 该启动收起计时"
        );
        assert!(panel.is_visible, "5 秒还没到，不该立刻收起");
    }

    #[test]
    fn auto_hide_held_while_agent_running() {
        let mut panel = empty_panel();
        let mut stuck = TaskNode::new("left spinning".into());
        stuck.status = TaskStatus::InProgress;
        add_root(&mut panel, stuck);

        panel.is_visible = true;
        panel.check_auto_hide(true);
        assert!(
            panel.auto_hide_at.is_none(),
            "agent 还在跑，in_progress 是真活跃，不该启动收起计时"
        );
    }

    #[test]
    fn auto_hide_collapses_after_delay_with_stuck_in_progress() {
        let mut panel = empty_panel();
        let mut stuck = TaskNode::new("left spinning".into());
        stuck.status = TaskStatus::InProgress;
        add_root(&mut panel, stuck);

        panel.is_visible = true;
        // 计时器已在 6 秒前启动
        panel.auto_hide_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(6));
        panel.check_auto_hide(false);
        assert!(!panel.is_visible, "超时后面板该收起");
        assert!(panel.auto_hide_at.is_none());
    }

    #[test]
    fn pending_holds_only_while_agent_runs_or_user_owns_the_list() {
        // agent 在跑：pending 是真待办，不能收起
        let mut panel = empty_panel();
        add_root(&mut panel, TaskNode::new("real work".into()));
        panel.is_visible = true;
        panel.check_auto_hide(true);
        assert!(
            panel.auto_hide_at.is_none(),
            "agent 还在跑，pending 任务不该启动收起计时"
        );

        // agent 停了、清单也没人动过：残留 pending 是过期状态，必须启动收起计时。
        // 这就是"todo 早就做完了，框却一直挂着"的成因。
        panel.check_auto_hide(false);
        assert!(
            panel.auto_hide_at.is_some(),
            "idle 残留 pending 该启动收起计时"
        );

        // 用户自己动过清单（面板按键写盘 / Ctrl+T 手动打开）：idle 也保持打开
        let mut owned = empty_panel();
        add_root(&mut owned, TaskNode::new("my own list".into()));
        owned.is_visible = true;
        owned.user_edited_since_load = true;
        owned.check_auto_hide(false);
        assert!(
            owned.auto_hide_at.is_none(),
            "用户自己在管的清单不能被自动收走"
        );
    }

    #[test]
    fn agent_write_releases_user_ownership() {
        let mut panel = empty_panel();
        add_root(&mut panel, TaskNode::new("agent work".into()));
        panel.is_visible = true;
        panel.user_edited_since_load = true;
        panel.mark_modified();
        panel.check_auto_hide(false);
        assert!(
            panel.auto_hide_at.is_some(),
            "agent 重新接管清单后，idle 残留该能收起"
        );
    }

    /// 只推进真实显隐链路，不调用会读磁盘的 `tick_task_panel`。
    fn tick_visibility(state: &mut crate::ui::state::ChatState) {
        state.task_panel.auto_show_if_needed(state.is_processing);
        state.task_panel.check_auto_hide(state.is_processing);
    }

    fn visibility_state(status: TaskStatus) -> (crate::ui::state::ChatState, String) {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.task_panel = empty_panel();
        state.task_panel.is_visible = false;
        let id = add_root(&mut state.task_panel, with_status("Run tests", status));
        (state, id)
    }

    fn expire_visibility_timer(state: &mut crate::ui::state::ChatState) {
        assert!(state.task_panel.auto_hide_at.is_some(), "应先启动收起计时");
        state.task_panel.auto_hide_at =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(6));
        tick_visibility(state);
        assert!(!state.task_panel.is_visible);
        assert!(state.task_panel.auto_hide_at.is_none());
    }

    #[test]
    fn visibility_ticks_do_not_reopen_idle_in_progress_after_auto_hide() {
        let (mut state, id) = visibility_state(TaskStatus::InProgress);
        state.is_processing = true;
        state.task_panel.mark_modified();
        tick_visibility(&mut state);
        assert!(state.task_panel.is_visible);
        assert!(state.task_panel.auto_hide_at.is_none());

        state.is_processing = false;
        tick_visibility(&mut state);
        let hide_at = state.task_panel.auto_hide_at;
        assert!(hide_at.is_some());
        for _ in 0..4 {
            tick_visibility(&mut state);
            assert_eq!(state.task_panel.auto_hide_at, hide_at, "收尾计时不能续期");
        }
        expire_visibility_timer(&mut state);
        for _ in 0..12 {
            tick_visibility(&mut state);
            assert!(!state.task_panel.is_visible, "普通 tick 不能重开残留任务");
            assert!(state.task_panel.auto_hide_at.is_none());
        }
        let task = state.task_panel.task_manager.get_task(&id).unwrap();
        assert_eq!(task.status, TaskStatus::InProgress);
        assert!(task.completed_at.is_none());
        assert_eq!(state.task_panel.task_manager.graph.nodes.len(), 1);
    }

    #[test]
    fn visibility_ticks_allow_one_reappearance_per_real_modification() {
        let (mut state, id) = visibility_state(TaskStatus::InProgress);
        for revision in 0..3 {
            state
                .task_panel
                .task_manager
                .get_task_mut(&id)
                .unwrap()
                .title = format!("Run tests {revision}");
            state.task_panel.mark_modified();
            tick_visibility(&mut state);
            assert!(state.task_panel.is_visible, "真实修改后应重新显示");
            expire_visibility_timer(&mut state);
            for _ in 0..8 {
                tick_visibility(&mut state);
                assert!(!state.task_panel.is_visible, "同一修改不能反复重开");
                assert!(state.task_panel.auto_hide_at.is_none());
            }
        }
    }

    #[test]
    fn visibility_ticks_allow_new_turns_to_reopen_remaining_work() {
        let (mut state, _) = visibility_state(TaskStatus::InProgress);
        state.task_panel.mark_modified();
        for _ in 0..3 {
            state.is_processing = true;
            for _ in 0..4 {
                tick_visibility(&mut state);
                assert!(state.task_panel.is_visible, "新回合可重新显示未完成任务");
                assert!(state.task_panel.auto_hide_at.is_none());
            }
            state.is_processing = false;
            tick_visibility(&mut state);
            expire_visibility_timer(&mut state);
            for _ in 0..4 {
                tick_visibility(&mut state);
                assert!(!state.task_panel.is_visible);
            }
        }
    }

    #[test]
    fn visibility_ticks_respect_manual_hiding_and_consume_modifications() {
        let (mut state, id) = visibility_state(TaskStatus::InProgress);
        state.is_processing = true;
        state.task_panel.mark_modified();
        tick_visibility(&mut state);
        state.task_panel.toggle_visibility();
        state
            .task_panel
            .task_manager
            .get_task_mut(&id)
            .unwrap()
            .title = "Still hidden".into();
        state.task_panel.mark_modified();
        for agent_active in [true, true, false, false, true] {
            state.is_processing = agent_active;
            tick_visibility(&mut state);
            assert!(!state.task_panel.is_visible);
            assert!(state.task_panel.manually_hidden);
        }
        assert!(
            !state.task_panel.tasks_modified_since_load,
            "手动隐藏时也应消费修改信号，不能延后重放"
        );

        state
            .task_panel
            .task_manager
            .graph
            .nodes
            .get_mut(&id)
            .unwrap()
            .status = TaskStatus::Completed;
        tick_visibility(&mut state);
        assert!(
            !state.task_panel.manually_hidden,
            "本批任务完成后解除手动隐藏"
        );
        assert!(!state.task_panel.is_visible);
        state
            .task_panel
            .task_manager
            .graph
            .nodes
            .get_mut(&id)
            .unwrap()
            .status = TaskStatus::Pending;
        state.task_panel.mark_modified();
        tick_visibility(&mut state);
        assert!(state.task_panel.is_visible);
    }

    #[test]
    fn visibility_ticks_collapse_idle_leftovers_and_keep_user_lists_open() {
        // agent 写下的 pending/blocked：回合内可见，回合结束后 5 秒收起
        for status in [TaskStatus::Pending, TaskStatus::Blocked] {
            let (mut state, _) = visibility_state(status.clone());
            state.is_processing = true;
            state.task_panel.mark_modified();
            tick_visibility(&mut state);
            assert!(
                state.task_panel.is_visible,
                "{status:?} 任务在回合内必须可见"
            );
            assert!(state.task_panel.auto_hide_at.is_none());

            state.is_processing = false;
            tick_visibility(&mut state);
            assert!(
                state.task_panel.auto_hide_at.is_some(),
                "{status:?} 残留该启动收起计时"
            );
            expire_visibility_timer(&mut state);
            for _ in 0..8 {
                tick_visibility(&mut state);
                assert!(
                    !state.task_panel.is_visible,
                    "{status:?} 残留不能被普通 tick 重开"
                );
                assert!(state.task_panel.auto_hide_at.is_none());
            }
        }

        // 用户手动按 Ctrl+T 打开的清单：idle 也不收起
        let (mut state, _) = visibility_state(TaskStatus::Pending);
        state.task_panel.mark_modified();
        tick_visibility(&mut state);
        state.task_panel.toggle_visibility();
        state.task_panel.toggle_visibility();
        for agent_active in [false, false, true, false] {
            state.is_processing = agent_active;
            tick_visibility(&mut state);
            assert!(
                state.task_panel.is_visible,
                "用户手动打开的清单不能自动收起"
            );
            assert!(state.task_panel.auto_hide_at.is_none());
        }
    }

    #[test]
    fn visibility_ticks_keep_goals_open_without_overriding_manual_hiding() {
        let (mut state, _) = visibility_state(TaskStatus::InProgress);
        state.task_panel.active_goals.push(goal(
            "active-goal",
            "Keep goal visible",
            crate::core::goal_tracking::GoalStatus::InProgress,
            50,
        ));
        state.task_panel.mark_modified();
        for agent_active in [true, false, false, true, false] {
            state.is_processing = agent_active;
            tick_visibility(&mut state);
            assert!(state.task_panel.is_visible);
            assert!(state.task_panel.auto_hide_at.is_none());
        }
        state.task_panel.toggle_visibility();
        for _ in 0..4 {
            tick_visibility(&mut state);
            assert!(!state.task_panel.is_visible);
        }
    }

    #[test]
    fn visibility_ticks_start_terminal_countdown_once_without_reopening() {
        for status in [TaskStatus::Completed, TaskStatus::Skipped] {
            let (mut state, id) = visibility_state(TaskStatus::InProgress);
            state.is_processing = true;
            state.task_panel.mark_modified();
            tick_visibility(&mut state);
            let task = state.task_panel.task_manager.get_task_mut(&id).unwrap();
            task.status = status;
            task.completed_at = Some(Utc::now());
            state.task_panel.mark_modified();
            tick_visibility(&mut state);
            let hide_at = state.task_panel.auto_hide_at;
            assert!(hide_at.is_some());
            for _ in 0..4 {
                state.task_panel.mark_modified();
                tick_visibility(&mut state);
                assert_eq!(state.task_panel.auto_hide_at, hide_at, "重复终态不能续期");
            }
            expire_visibility_timer(&mut state);
            for agent_active in [true, false, true, false] {
                state.is_processing = agent_active;
                tick_visibility(&mut state);
                assert!(!state.task_panel.is_visible, "已结束的任务不能自动重开面板");
                assert!(state.task_panel.auto_hide_at.is_none());
            }
        }
    }

    #[test]
    fn visibility_ticks_do_not_show_initial_load_or_reopen_cleared_list() {
        let (mut state, _) = visibility_state(TaskStatus::Pending);
        for _ in 0..4 {
            tick_visibility(&mut state);
            assert!(!state.task_panel.is_visible, "启动加载不是任务修改");
        }
        state.task_panel.mark_modified();
        tick_visibility(&mut state);
        assert!(state.task_panel.is_visible);
        state.task_panel.task_manager.graph.nodes.clear();
        state.task_panel.task_manager.graph.root_ids.clear();
        state.task_panel.mark_modified();
        for agent_active in [false, false, true, false] {
            state.is_processing = agent_active;
            tick_visibility(&mut state);
            assert!(!state.task_panel.is_visible, "空清单应立即收起且不再重开");
            assert!(state.task_panel.auto_hide_at.is_none());
        }
    }

    // ── C. 手动勾选与 TTL 盖章 ──────────────────────────────────────
    // 走自由的 `toggle_task_status` 而不是 `TaskPanel::toggle_status`：
    // 后者末尾 save() 会写 cwd 下的真实 .star/tasks.json，测试不能落盘。

    /// 回归：手动勾完成必须同步盖 `completed_at`。`is_completed_expired` 只认
    /// 这个字段，不盖章的话 项永远不过期、永远排在清单最前——就是"Todo
    /// 有残留"。
    #[test]
    fn toggling_to_completed_stamps_completed_at() {
        let mut task = TaskNode::new("run tests".into());
        toggle_task_status(&mut task);
        assert_eq!(task.status, TaskStatus::Completed);
        assert!(task.completed_at.is_some(), "勾完成要盖章，TTL 才走得动");
    }

    /// 回归：把已完成项重新打开，旧章必须清掉，否则 30s TTL 会把它当
    /// 已完成项从清单里删掉（`collect_nodes` 直接 return）。
    #[test]
    fn toggling_back_to_pending_clears_completed_at() {
        let mut task = TaskNode::new("run tests".into());
        task.status = TaskStatus::Completed;
        task.completed_at = Some(Utc::now() - chrono::Duration::seconds(120));

        toggle_task_status(&mut task);

        assert_eq!(task.status, TaskStatus::Pending);
        assert!(
            task.completed_at.is_none(),
            "重开的项目必须清掉完成时间戳，否则会被 TTL 误删"
        );
    }

    /// 编辑中不 reload，否则正在改的行会被磁盘数据冲掉。
    #[test]
    fn reload_if_stale_is_noop_while_editing() {
        let mut panel = empty_panel();
        panel.editing_task_id = Some("some-id".to_string());
        // 哪怕把 mtime 改成"远比磁盘旧"（下一帧本应触发 reload），编辑中也锁住
        panel.last_loaded_mtime = Some(std::time::UNIX_EPOCH);
        panel.reload_if_stale();
        assert_eq!(
            panel.last_loaded_mtime,
            Some(std::time::UNIX_EPOCH),
            "编辑中不能 reload"
        );
    }

    // ── D. goal 进度段 ─────────────────────────────────────────────

    #[test]
    fn goals_in_subdirectories_share_the_command_persistence_path() {
        use crate::core::goal_tracking::persistence::project_goals_path;
        use crate::core::goal_tracking::{GoalManager, GoalPriority};
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("src/nested");
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(&child).unwrap();
        let path = project_goals_path(&child);
        assert_eq!(TaskPanel::goals_file_for_workspace(&child), path);
        assert_eq!(TaskPanel::goals_file_for_workspace(dir.path()), path);
        assert!(!dir.path().join(".star").exists());

        let mut mgr = GoalManager::new(Some(path.to_str().unwrap()));
        let id = mgr
            .create_goal("Shared goal", None, GoalPriority::Medium)
            .unwrap();
        let mut panel = empty_panel();
        (panel.active_goals, panel.last_goals_mtime) =
            TaskPanel::load_active_goals_from(&TaskPanel::goals_file_for_workspace(&child));
        assert_eq!(panel.active_goals.len(), 1);
        assert_eq!(panel.active_goals[0].id, id);
        assert!(panel.last_goals_mtime.is_some());
        assert!(!child.join(".star").exists());

        mgr.clear_all_goals().unwrap();
        let (goals, _) =
            TaskPanel::load_active_goals_from(&TaskPanel::goals_file_for_workspace(&child));
        assert!(goals.is_empty());
    }

    #[test]
    fn load_active_goals_keeps_inprogress_only_newest_first() {
        use crate::core::goal_tracking::GoalStatus;
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join(".star");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("goals.json"),
            serde_json::to_string(&[
                goal("11111111-0000", "新的 50%", GoalStatus::InProgress, 50),
                goal("22222222-0000", "完成的不显示", GoalStatus::Completed, 100),
                goal("33333333-0000", "更早的", GoalStatus::InProgress, 10),
            ])
            .unwrap(),
        )
        .unwrap();

        let (goals, mtime) = TaskPanel::load_active_goals_from(&d.join("goals.json"));
        assert!(mtime.is_some(), "要拿到 mtime 才能做自愈比对");
        assert_eq!(goals.len(), 2, "完成/取消的 goal 不进面板");
        assert_eq!(
            goals[0].title, "新的 50%",
            "新的排前面（与 /goal list 一致）"
        );
        assert_eq!(goals[0].progress, 50);
    }

    #[test]
    fn load_active_goals_survives_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let (goals, mtime) =
            TaskPanel::load_active_goals_from(&dir.path().join(".star").join("goals.json"));
        assert!(goals.is_empty());
        assert!(mtime.is_none());
    }

    #[test]
    fn active_goal_holds_the_panel_open() {
        use crate::core::goal_tracking::GoalStatus;
        let mut panel = empty_panel();
        panel.active_goals.push(goal(
            "11111111-0000",
            "测试 goal",
            GoalStatus::InProgress,
            50,
        ));
        panel.is_visible = true;

        panel.check_auto_hide(false);
        assert!(
            panel.auto_hide_at.is_none(),
            "active goal 不该启动收起计时（不然 5 秒后进度条被收走）"
        );
        assert!(panel.is_visible);
    }

    #[test]
    fn selection_offsets_skip_goal_rows() {
        use crate::core::goal_tracking::GoalStatus;
        let mut panel = empty_panel();
        panel.active_goals.push(goal(
            "11111111-0000",
            "测试 goal",
            GoalStatus::InProgress,
            50,
        ));
        // 两个任务：偏移 1 之后才是任务行（TaskNode 的 id 是 UUID，先接住）
        let t1 = TaskNode::new("task one".into());
        let t1_id = t1.id.clone();
        panel.task_manager.graph.root_ids.push(t1_id.clone());
        panel.task_manager.graph.nodes.insert(t1_id.clone(), t1);
        let t2 = TaskNode::new("task two".into());
        let t2_id = t2.id.clone();
        panel.task_manager.graph.root_ids.push(t2_id.clone());
        panel.task_manager.graph.nodes.insert(t2_id.clone(), t2);

        // 索引 0 是 goal 行：不属于任务，返回 None
        panel.list_state.select(Some(0));
        assert_eq!(panel.get_selected_task_id(), None);

        panel.list_state.select(Some(1));
        assert_eq!(
            panel.get_selected_task_id(),
            Some(t1_id.clone()),
            "跳过 goal 偏移索到第一个任务"
        );
        panel.list_state.select(Some(2));
        assert_eq!(
            panel.get_selected_task_id(),
            Some(t2_id),
            "索引 2 → 第二个任务"
        );

        // next 从 None 出发落在第一个任务（跳过 goal 偏移），末尾之后回绕
        panel.list_state.select(None);
        panel.next();
        assert_eq!(panel.list_state.selected(), Some(1), "next → 第一个任务");
        panel.next();
        assert_eq!(panel.list_state.selected(), Some(2));
        panel.next();
        assert_eq!(
            panel.list_state.selected(),
            Some(1),
            "末尾之后回到第一个任务"
        );

        // previous 从 None 出发落在最后一个任务，再往前回到第一个任务
        panel.list_state.select(None);
        panel.previous();
        assert_eq!(
            panel.list_state.selected(),
            Some(2),
            "previous → 最后一个任务"
        );
        panel.previous();
        assert_eq!(panel.list_state.selected(), Some(1), "往前回到第一个任务");
        panel.previous();
        assert_eq!(panel.list_state.selected(), Some(2), "不会越过 goal 行越界");
    }

    // ── E. 实际渲染 ────────────────────────────────────────────────

    /// 按布局高度把面板画进 TestBackend，返回逐行纯文本。
    fn render_rows(panel: &mut TaskPanel, width: u16, agent_active: bool) -> Vec<String> {
        use ratatui::{backend::TestBackend, Terminal};
        let height = panel.preferred_height();
        let theme = Theme::default_dark();
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|f| {
                render_task_panel_mut(
                    f,
                    Rect::new(0, 0, width, height),
                    panel,
                    &theme,
                    0,
                    agent_active,
                )
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    fn with_status(title: &str, status: TaskStatus) -> TaskNode {
        let mut node = TaskNode::new(title.into());
        if status == TaskStatus::Completed {
            node.completed_at = Some(Utc::now());
        }
        node.status = status;
        node
    }

    #[test]
    fn render_probe_prints_typical_scenarios() {
        use crate::core::goal_tracking::GoalStatus;

        // 场景 1：3 项混合状态，agent 在跑
        let mut panel = empty_panel();
        add_root(
            &mut panel,
            with_status("Read config", TaskStatus::Completed),
        );
        let mut running = with_status("Run tests", TaskStatus::InProgress);
        running.active_form = Some("Running tests".into());
        add_root(&mut panel, running);
        add_root(&mut panel, with_status("Write report", TaskStatus::Pending));
        println!("--- scenario 1: mixed, agent active ---");
        for row in render_rows(&mut panel, 60, true) {
            println!("{row}");
        }

        // 场景 2：1 完成 + 7 pending，超过 8 行 cap
        let mut panel = empty_panel();
        add_root(
            &mut panel,
            with_status("step 0 done", TaskStatus::Completed),
        );
        for i in 1..=7 {
            add_root(
                &mut panel,
                with_status(&format!("step {i}"), TaskStatus::Pending),
            );
        }
        println!("--- scenario 2: over the 8-row cap ---");
        for row in render_rows(&mut panel, 60, false) {
            println!("{row}");
        }

        // 场景 3：goal + 任务
        let mut panel = empty_panel();
        panel.active_goals.push(goal(
            "11111111-0000",
            "测试下 task面板的显示",
            GoalStatus::InProgress,
            40,
        ));
        add_root(&mut panel, with_status("step a", TaskStatus::Completed));
        add_root(&mut panel, with_status("step b", TaskStatus::Pending));
        println!("--- scenario 3: goal + tasks ---");
        for row in render_rows(&mut panel, 60, false) {
            println!("{row}");
        }

        // 场景 4：只有 goal，没有任务
        let mut panel = empty_panel();
        panel.active_goals.push(goal(
            "11111111-0000",
            "only a goal",
            GoalStatus::InProgress,
            0,
        ));
        println!("--- scenario 4: goal only ---");
        for row in render_rows(&mut panel, 60, false) {
            println!("{row}");
        }

        // 场景 5：空清单
        let mut panel = empty_panel();
        println!("--- scenario 5: empty ---");
        for row in render_rows(&mut panel, 60, false) {
            println!("{row}");
        }

        // 场景 6：窄终端 + 长标题 goal
        let mut panel = empty_panel();
        panel.active_goals.push(goal(
            "11111111-0000",
            "a fairly long goal title that will not fit in a narrow terminal",
            GoalStatus::InProgress,
            40,
        ));
        add_root(&mut panel, with_status("step a", TaskStatus::Pending));
        println!("--- scenario 6: narrow, long goal title ---");
        for row in render_rows(&mut panel, 40, false) {
            println!("{row}");
        }
    }

    /// 头部标题文案走 i18n（`ui.tasks.header`），断言从键取期望值，
    /// 避免改文案时测试跟着失效。
    fn task_header_label(count: usize) -> String {
        crate::core::i18n::t1("ui.tasks.header").replace("{count}", &count.to_string())
    }

    fn goals_header_label(count: usize) -> String {
        crate::core::i18n::t1("ui.tasks.goals_header").replace("{count}", &count.to_string())
    }

    /// 头部计数必须自洽：`N` 等于 done + in_progress + open。
    /// Blocked/Skipped 既不完成也不进行中，归入 open——它们和 pending 一样
    /// 用 ▫ 图标，不计入会让头部数字与实际行数对不上。
    #[test]
    fn header_counts_blocked_and_skipped_as_open() {
        let mut panel = empty_panel();
        add_root(&mut panel, with_status("blocked one", TaskStatus::Blocked));
        add_root(&mut panel, with_status("skipped one", TaskStatus::Skipped));
        add_root(&mut panel, with_status("pending one", TaskStatus::Pending));

        let rows = render_rows(&mut panel, 80, false);
        let header = &rows[0];
        let expected = format!("{} · 0 done · 0 active · 3 open", task_header_label(3));
        assert!(
            header.contains(&expected),
            "头部应把 blocked/skipped 计入 open，实际 {header:?}"
        );
    }

    /// 头部计数只统计实际渲染出来的行：超过 30s TTL 的已完成项已从清单里消失，
    /// 不能再让 "N · done · active · open" 出现数字对不上行数的展示。
    #[test]
    fn header_counts_only_rendered_rows() {
        let mut panel = empty_panel();
        let mut stale = with_status("stale done", TaskStatus::Completed);
        stale.completed_at = Some(Utc::now() - chrono::Duration::seconds(31));
        add_root(&mut panel, stale);
        add_root(&mut panel, with_status("fresh done", TaskStatus::Completed));
        add_root(&mut panel, with_status("write report", TaskStatus::Pending));

        let rows = render_rows(&mut panel, 80, false);
        let header = &rows[0];
        let expected = format!("{} · 1 done · 0 active · 1 open", task_header_label(2));
        assert!(
            header.contains(&expected),
            "头部只应统计画出来的行，实际 {header:?}"
        );
        assert!(rows.iter().any(|row| row.contains("fresh done")));
        assert!(!rows.iter().any(|row| row.contains("stale done")));
    }

    /// 固定内存数据；目标时间不会参与外观，任务也不使用依赖墙钟的完成状态。
    fn readability_panel() -> TaskPanel {
        use crate::core::goal_tracking::GoalStatus;
        let mut panel = empty_panel();
        for (title, progress) in [
            ("Review launch plan", 0),
            ("修复底部面板可读性", 40),
            ("Ship release", 95),
        ] {
            panel.active_goals.push(goal(
                "hidden-goal-id",
                title,
                GoalStatus::InProgress,
                progress,
            ));
        }
        let mut running = with_status("Run tests", TaskStatus::InProgress);
        running.active_form = Some("Running focused tests".into());
        add_root(&mut panel, running);
        add_root(&mut panel, with_status("Write report", TaskStatus::Pending));
        panel
    }

    #[test]
    fn goal_rows_only_show_title_and_percentage() {
        use crate::core::goal_tracking::GoalStatus;
        let mut panel = empty_panel();
        panel.active_goals.push(goal(
            "aaaaaaaa-stale",
            "stale goal",
            GoalStatus::InProgress,
            0,
        ));
        panel.active_goals.push(goal(
            "bbbbbbbb-fresh",
            "fresh goal",
            GoalStatus::InProgress,
            150,
        ));
        let rows = render_rows(&mut panel, 40, false);
        assert!(rows[0].contains(&goals_header_label(2)));
        assert!(rows[1].contains("0% stale goal"));
        assert!(rows[2].contains("100% fresh goal"));
        let text = rows.join("\n");
        // 噪声列表不能放空串：`contains("")` 恒为真，断言会永远失败。
        for noise in ["░", "█", "aaaaaaaa", "bbbbbbbb", "d ·", "Next:"] {
            assert!(!text.contains(noise), "目标摘要不应包含噪声 {noise:?}");
        }
    }

    #[test]
    fn preferred_height_is_bounded_and_does_not_reserve_next_hint() {
        let mut panel = empty_panel();
        assert_eq!(panel.preferred_height(), 3);
        add_root(&mut panel, TaskNode::new("only task".into()));
        assert_eq!(panel.preferred_height(), 3);
        let source = readability_panel();
        panel.active_goals = source
            .active_goals
            .iter()
            .cycle()
            .take(300)
            .cloned()
            .collect();
        assert!(panel.preferred_height() <= 8);
        let rows = render_rows(&mut panel, 40, false);
        assert!(rows[0].contains(&format!("{} (+297)", goals_header_label(300))));
        assert!(rows.iter().any(|row| row.contains(&task_header_label(1))));
        assert!(rows.iter().any(|row| row.contains("only task")));
    }

    #[test]
    fn selection_and_scrolling_do_not_scroll_away_section_headers() {
        let mut panel = readability_panel();
        for i in 0..10 {
            add_root(&mut panel, TaskNode::new(format!("extra task {i}")));
        }
        let last_task = panel.flatten_tasks().last().unwrap().0.id.clone();
        panel.previous();
        let rows = render_rows(&mut panel, 40, false);
        assert_eq!(panel.get_selected_task_id(), Some(last_task));
        assert!(panel.list_state.offset() > 0);
        assert!(rows[0].contains(&goals_header_label(3)));
        assert!(rows[4].contains(&task_header_label(12)));
        assert!(rows[6].contains("> ▫ extra task 9"));
        assert!(rows[1].contains("Review launch plan"));
        panel.next();
        assert_eq!(panel.list_state.selected(), Some(3));
        let rows = render_rows(&mut panel, 40, false);
        assert!(rows[5].contains("> ● Running focused tests"));
    }

    #[test]
    fn goal_only_navigation_never_selects_a_goal() {
        let mut panel = readability_panel();
        panel.task_manager = TaskManager::new();
        panel.next();
        assert_eq!(panel.list_state.selected(), None);
        panel.previous();
        assert_eq!(panel.list_state.selected(), None);
        panel.cycle_view_mode();
        assert_eq!(panel.list_state.selected(), None);
    }

    #[test]
    fn cycling_view_mode_preserves_task_selection_offset() {
        let mut panel = readability_panel();
        panel.cycle_view_mode();
        assert_eq!(panel.list_state.selected(), Some(3));
        assert!(panel.get_selected_task_id().is_some());
    }

    #[test]
    fn short_layout_keeps_task_row_and_both_section_labels() {
        let mut panel = readability_panel();
        let output = crate::ui::test_support::capture(26, 4, |f| {
            render_task_panel_mut(f, f.area(), &mut panel, &Theme::default_dark(), 0, false);
        });
        assert!(output.contains(&goals_header_label(3)));
        assert!(output.contains(&task_header_label(2)));
        assert!(output.contains("Review launch"));
        assert!(output.contains("Running focused"));
        // 不同源点、宽高都走同一实际矩形计算，鼠标/后续组件无需猜测新增标题行。
        for height in 1..=6 {
            let inner = Rect::new(4, 7, 24, height);
            let (goals, tasks, header) = section_areas(inner, 20, true);
            assert!(tasks.height >= 1);
            assert_eq!(goals.height + tasks.height + u16::from(header), height);
            assert_eq!(tasks.bottom(), inner.bottom());
        }
    }

    #[test]
    fn real_app_layout_keeps_chat_mouse_bounds_above_compact_panel() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, Terminal};
        for height in [16, 24, 32] {
            let mut state = crate::ui::state::ChatState::test_fixture();
            state.task_panel = readability_panel();
            let goals = state.task_panel.active_goals.clone();
            state.task_panel.active_goals = goals.iter().cycle().take(30).cloned().collect();
            let mut terminal = Terminal::new(TestBackend::new(40, height)).unwrap();
            terminal
                .draw(|f| crate::ui::app::draw_ui(f, &mut state))
                .unwrap();
            let buffer = terminal.backend().buffer();
            let rows: Vec<_> = (0..height)
                .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect();
            let top = rows
                .iter()
                .position(|row| row.contains(&goals_header_label(30)))
                .unwrap();
            let bottom = rows
                .iter()
                .enumerate()
                .skip(top)
                .find(|(_, row)| row.starts_with('╰'))
                .unwrap()
                .0;
            assert!(bottom - top < 8, "真实面板不能随目标数增高");
            assert!(rows[top..bottom]
                .iter()
                .any(|row| row.contains(&task_header_label(2))));
            let chat = state.last_chat_area.unwrap();
            assert!(chat.height >= 3, "高度 {height} 的终端必须保留聊天区");
            assert!(chat.bottom() <= top as u16, "聊天命中区不能延伸到面板");
            crate::ui::events::mouse::handle_mouse_event(
                &mut state,
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 5,
                    row: top as u16 + 1,
                    modifiers: KeyModifiers::NONE,
                },
            );
            assert!(
                !state.text_selection.is_selecting,
                "点击目标摘要不能误选聊天内容"
            );
        }
    }

    #[test]
    fn snapshot_task_panel_readable_mixed() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.task_panel = readability_panel();
        state.task_panel.next();
        crate::ui::test_support::assert_render!("task_panel_readable_mixed", 60, 8, |f| {
            render_task_panel_mut(
                f,
                f.area(),
                &mut state.task_panel,
                &Theme::default_dark(),
                0,
                false,
            );
        });
    }

    #[test]
    fn snapshot_task_panel_readable_narrow() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.task_panel = readability_panel();
        crate::ui::test_support::assert_render!("task_panel_readable_narrow", 26, 8, |f| {
            render_task_panel_mut(
                f,
                f.area(),
                &mut state.task_panel,
                &Theme::default_dark(),
                0,
                false,
            );
        });
    }

    #[test]
    fn snapshot_task_panel_readable_goals_only() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.task_panel = readability_panel();
        state.task_panel.task_manager = TaskManager::new();
        crate::ui::test_support::assert_render!("task_panel_readable_goals_only", 32, 5, |f| {
            render_task_panel_mut(
                f,
                f.area(),
                &mut state.task_panel,
                &Theme::default_dark(),
                0,
                false,
            );
        });
    }

    #[test]
    fn snapshot_task_panel_readable_tasks_only() {
        let mut state = crate::ui::state::ChatState::test_fixture();
        state.task_panel = readability_panel();
        state.task_panel.active_goals.clear();
        crate::ui::test_support::assert_render!("task_panel_readable_tasks_only", 44, 4, |f| {
            render_task_panel_mut(
                f,
                f.area(),
                &mut state.task_panel,
                &Theme::default_dark(),
                0,
                false,
            );
        });
    }
}
