//! zapit 应用逻辑库：频道列表与播放会话协调器（UI 无关）。
//!
//! bin 目标（zapit）持有 egui UI 与 libmpv/GL 装配；lib 目标暴露
//! [`catalog::ChannelCatalog`] 和 [`playback::Coordinator`] 供单元测试与
//! 集成测试无头驱动（播放器传 `None` 即可，重连资格来自 `Running` 事件而非真实渲染）。

pub mod catalog;
pub mod playback;
pub mod user_error;
