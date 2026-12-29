//! Hook 实际执行入口：store 注册触发事件，settings_hooks 解析配置，runner 执行。
//! 事件覆盖必须核实 ManagedHookEvent 的触发点，不能以参考枚举代替运行时证据。
pub mod async_hooks;
pub mod chain;
pub mod function_hooks;
pub mod policy;
pub mod runner;
pub mod settings_hooks;
pub mod store;
pub mod types;
