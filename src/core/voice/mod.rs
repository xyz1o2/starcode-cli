//! 语音配置
//!
//! 只保留 `/voice` 命令实际使用的配置对象。音频捕获、STT/TTS 引擎此前是
//! 未接线的占位实现（返回固定文本或静音帧），已移除；重新实现时应从
//! `VoiceConfig` 的消费点接入，而不是先堆放空壳。

pub mod config;

pub use config::VoiceConfig;
