//! 跨文件复用的 UI 标签常量（同一控件在多个文件里实现的场景）。
//!
//! 与 [icons.rs](`super::icons`) 的分工：
//! - icons.rs 管「字形」（豆腐防护 + 图标语义对照 + 全源码扫描测试）
//! - 本模块管「整段标签」：同一文案出现在 ≥2 个文件、必须同步改的，
//!   提成常量防漂移（改一处忘另一处的实锤：💾 保存 project.yaml 曾在
//!   settings / targets 各写一份）
//!
//! 不进本模块的：
//! - 通用词撞词（取消 / 重命名 / 状态…）——上下文不同，常量化会制造虚假耦合；
//! - 一次性文案——写字面量即可，icons.rs 的扫描测试兜底正确性；
//! - 带插值的文案（format! 模板必须是字面量，const 进不去）。
//!
//! 静态拼接用 concat!（编译期零开销）：`concat!(BTN_DELETE, "（全部）")`。

/// 删除类按钮（工具 / 目标 / 项目树右键）
pub const BTN_DELETE: &str = "🗑 删除";
/// 目录浏览按钮（项目本地目录 / 工具目录 / 克隆目标）
pub const BTN_BROWSE: &str = "📂 浏览…";
/// 添加条目按钮（工具覆盖 / 目标表）
pub const BTN_ADD: &str = "＋ 添加";
/// 新建流程：入口按钮 + 弹窗标题
pub const BTN_NEW_JOB: &str = "＋ 新建流程";
/// 新建工程：入口按钮 + 弹窗标题
pub const BTN_NEW_PROJECT: &str = "＋ 新建工程";
/// 定时设置按钮 / 定时标签
pub const BTN_SCHEDULE: &str = "⏰ 定时";
/// 工具管理入口 / 标签页名
pub const BTN_TOOL_MANAGER: &str = "🔧 工具管理";
/// 保存 project.yaml（目标编辑器与工具编辑器各一处实现，必须同步）
pub const BTN_SAVE_PROJECT_YAML: &str = "💾 保存 project.yaml";
/// 目录选择对话框标题
pub const TITLE_PICK_PROJECT_DIR: &str = "选择项目本地目录";
/// 运行中禁改盘的悬停提示
pub const HINT_RUN_PAUSE_SAVE: &str = "有流程运行中，暂停保存";
/// 未保存修改的黄色提示
pub const HINT_UNSAVED: &str = "（有未保存修改）";
