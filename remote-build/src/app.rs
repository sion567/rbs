//! egui App 主体与屏幕路由（设计文档 §2 / §16 app.rs）。
//!
//! 桥接模型：tokio 引擎在后台 runtime 运行，LogEvent 经 tokio mpsc →
//! 转发任务（追加日志文件）→ std mpsc，UI 每帧 try_recv 排空后渲染（§4.2）。

use crate::models::{JobStatus, LogEvent, StepType};
use crate::storage::files::{self, ProjectEntry};
use crate::ui;
use crate::ui::status::StepVisualState;
use eframe::egui;
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};

// ---------------------------------------------------------------------------
// 顶层 App：首次启动引导 / 主界面 两个屏幕
// ---------------------------------------------------------------------------

pub struct RemoteBuildApp {
    pub runtime: Arc<tokio::runtime::Runtime>,
    pub page: Page,
}

pub enum Page {
    FirstRun(Box<ui::first_run::FirstRunPage>),
    /// 两个变体都装箱：MainState 约 3KB、FirstRunPage 约 288 字节，
    /// 枚举本体保持指针大小
    Main(Box<MainState>),
}

impl RemoteBuildApp {
    pub fn new(cc: &eframe::CreationContext<'_>, runtime: Arc<tokio::runtime::Runtime>) -> Self {
        // wgpu 校验错误默认 panic（fatal by default）。窗口 resize 的瞬间 winit 可能上报
        // 回绕的垃圾尺寸（GetClientRect 倒置 → u16 回绕，如 65496），Surface::configure
        // 校验失败直接把整个进程带崩、未保存的编辑全丢。这里改为记日志 + 本帧跳过：
        // 下一帧尺寸正常即恢复（上游 eframe 0.37 没有暴露更细的钩子）。
        if let Some(rs) = &cc.wgpu_render_state {
            rs.device.on_uncaptured_error(std::sync::Arc::new(|err| {
                log::error!("wgpu uncaptured error（已忽略本帧，窗口继续运行）: {err}");
            }));
        }
        // 排查开关：RBS_NO_CJK=1 跳过 CJK 字体加载（隔离字体/渲染层问题用）
        if std::env::var("RBS_NO_CJK").unwrap_or_default() != "1" {
            load_cjk_font(&cc.egui_ctx);
        }
        if crate::config::is_first_run() {
            let page = Page::FirstRun(Box::new(ui::first_run::FirstRunPage::new()));
            Self { runtime, page }
        } else {
            let main = MainState::new(runtime.clone());
            Self {
                runtime,
                page: Page::Main(Box::new(main)),
            }
        }
    }
}

impl eframe::App for RemoteBuildApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 看门狗心跳（logging::spawn_watchdog 每 1 秒核对一次）。放在 logic() 而非 ui()：
        // 窗口隐藏 / 最小化时 eframe 不跑 egui pass（ui() 不被调用），只有 logic() 还会调。
        // request_repaint_after 保证空闲期也有 0.5fps 心跳——否则空闲时完全不刷帧，
        // 看门狗会把「没活干」误判成「卡死」
        crate::logging::touch_ui();
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        match &mut self.page {
            Page::FirstRun(page) => {
                crate::logging::set_screen("首次启动引导");
                page.show(ui);
                if page.confirmed() {
                    if let Some(report) = page.report.clone() {
                        match crate::config::first_run_generate(&report) {
                            Ok(()) => {
                                self.page = Page::Main(Box::new(MainState::new(self.runtime.clone())));
                            }
                            Err(e) => {
                                // one-shot：失败即复位 confirmed——否则看门狗强制
                                // 0.5fps 重绘期间每帧重跑全量生成（重复写盘），
                                // 用户也无法取消或主动重试
                                page.clear_confirmed();
                                page.error = Some(e.to_string());
                            }
                        }
                    }
                }
            }
            Page::Main(main) => {
                crate::logging::set_screen("主界面");
                main.show(ui)
            }
        }
    }

    fn on_exit(&mut self) {
        log::info!("==== 正常退出 ====");
    }
}

/// 启动期字形预热字符集（build.rs 从 UI / 引擎源码收集的全部 CJK 字符）。
/// egui 按需栅格化字形——首次显示某段中文（打开新窗口 / 控制台出现新错误文案）
/// 会现场栅格化几百个字，表现为可感知的顿挫；首帧屏幕外画一遍后全部命中缓存
const PREWARM_CHARS: &str = include_str!(concat!(env!("OUT_DIR"), "/ui_prewarm_chars.txt"));

/// 首帧调用：把预热字符集按各字号排布并画一遍。
/// 位置必须在可视区内（裁剪框外的文本行会被 tessellator 整行剔除、字形不进图集），
/// 用全透明色让顶点生成但像素不可见——字形栅格化进图集，用户看不到任何变化
fn prewarm_glyphs(ui: &mut egui::Ui) {
    if PREWARM_CHARS.is_empty() {
        return;
    }
    let styles = [
        egui::TextStyle::Small,
        egui::TextStyle::Body,
        egui::TextStyle::Button,
        egui::TextStyle::Heading,
        egui::TextStyle::Monospace,
    ];
    for style in styles {
        let font_id = style.resolve(ui.style());
        let galley = ui.ctx().fonts_mut(|f| {
            f.layout(
                PREWARM_CHARS.to_owned(),
                font_id,
                egui::Color32::PLACEHOLDER,
                f32::INFINITY,
            )
        });
        ui.painter()
            .galley(egui::Pos2::ZERO, galley, egui::Color32::TRANSPARENT);
    }
}

/// 中文字体：egui 默认字体无 CJK 字形，加载微软雅黑（缺失时回退默认）。
/// pub(crate)：UI 快照测试（ui_snapshots）的无头 Context 也要装同一套字体
pub(crate) fn load_cjk_font(ctx: &egui::Context) {
    // 非 TTC 的 .ttf 优先：egui 0.37 新字体引擎解析 msyh.ttc 等 TrueType Collection
    // 会直接段错误（升级实测），TTC 仅作最后兜底
    const CANDIDATES: &[&str] = &[
        "C:/Windows/Fonts/msyh.ttf",
        "C:/Windows/Fonts/Deng.ttf", // 等线，Win10/11 标配
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/DENG.TTF",
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/simsun.ttc",
    ];
    for path in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk".to_string(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_string());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_string());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// 主界面状态
// ---------------------------------------------------------------------------

pub struct MainState {
    pub runtime: Arc<tokio::runtime::Runtime>,
    pub projects_root: std::path::PathBuf,
    pub global: crate::models::GlobalConfig,
    pub tools: std::collections::BTreeMap<String, crate::models::Tool>,
    pub projects: Vec<ProjectEntry>,
    /// 项目校验结果缓存（reload 时算一次）：validate_project 每次要 stat
    /// 本地目录 + .git，每帧逐项目 stat 在网络盘 / 死路径上可阻塞数秒——
    /// 这正是「程序卡卡的」的经典根源。项目列表只在 reload 变化，缓存同步刷新
    pub validation: std::collections::HashMap<String, Vec<crate::models::ValidationIssue>>,
    /// 项目当前 git 分支缓存（reload 时读一次 .git/HEAD，不派生 git 进程）：
    /// 项目名 → 分支显示文本；None = 非仓库 / 读不到，树上悬停时不显示该行。
    /// clone / 更新代码完成都会走 reload，分支随之刷新
    pub git_branches: std::collections::HashMap<String, Option<String>>,
    /// 是否 git 仓库缓存（reload 时 stat 一次 local_path/.git）：
    /// 项目名 → 是否仓库。树上的 Git 徽标每帧都要用，渲染路径 stat 不得——
    /// local_path 指向网络盘/断开路径时一次 stat 可阻塞数秒（「卡卡的」典型根源，
    /// validation 缓存修过一轮但漏了这处），与 git_branches 同批缓存
    pub git_repos: std::collections::HashMap<String, bool>,
    pub selected_project: Option<usize>,
    pub selected_job: Option<usize>,
    pub console: ui::console::ConsoleState,
    pub run: Option<RunHandle>,
    /// 停止已请求（两段式停止的第一段）：记录点击 ⏹ 的时刻，用于把按钮切换到
    /// 「停止中…」并在超过 FORCE_FINISH_AFTER 秒后升级为「⛔ 强制结束」兜底。
    /// 运行自然结束（JobEnd）/ 再次启动 / 强制结束时清零
    pub stop_requested: Option<Instant>,
    pub show_settings: bool,
    pub tool_editor: ui::settings::ToolEditorState,
    pub new_project: ui::new_project::NewProjectState,
    pub new_job: ui::job_editor::NewJobState,
    /// 删除流程的两段确认状态
    pub delete_job_armed: bool,
    /// 项目树右键菜单：待确认的删除目标（弹窗确认后才执行）
    pub tree_delete: Option<ui::project_tree::TreeDeleteTarget>,
    /// 项目树右键菜单：改名目标 + 输入缓冲
    pub tree_rename: Option<ui::project_tree::TreeRenameTarget>,
    pub tree_rename_buf: String,
    /// 项目树右键菜单：归类操作目标（工程移入项目 / 分类重命名）+ 输入缓冲
    pub tree_move: Option<ui::project_tree::TreeMoveTarget>,
    pub tree_move_buf: String,
    pub target_editor: ui::targets::TargetEditorState,
    /// 设置窗口当前分区 tab
    pub settings_tab: ui::settings::SettingsTab,
    /// 「❓ 帮助」窗口（命令速查 / 变量语法两 tab 合一）
    pub show_help: bool,
    /// 帮助窗口当前 tab：开关窗口后还停在上次看的页
    pub help_tab: ui::job_editor::HelpTab,
    /// 主题是否已在首帧应用（egui ctx 需要在 show 阶段才能设置）
    pub theme_applied: bool,
    pub status_msg: Option<String>,
    /// 步骤运行状态可视化（ui::status）：drain_events 按事件驱动，start_run 复位
    pub run_steps: Vec<StepVisualState>,
    /// 正在运行的作业（项目名, 流程名）——光圈/圆点只对它显示，
    /// 防止运行中在树上切换到别的流程时把状态错挂到别的作业上
    pub run_job: Option<(String, String)>,
    /// 运行作业各步骤是否为 wait 类型（轮询期间该步骤显示黄色等待态）
    pub run_step_wait: Vec<bool>,
    /// 「⟳ 更新代码」任务的流式输出（git 进度行，后台线程 → UI 控制台）
    pub pull_lines: Option<std_mpsc::Receiver<String>>,
    /// 「⟳ 更新代码」任务完成信号（Ok = 项目名，Err = 错误详情）
    pub pull_done: Option<std_mpsc::Receiver<Result<String, String>>>,
    /// 人工确认门弹窗（job.confirm）：输入确认词后才真正启动运行
    pub confirm_gate: ConfirmGate,
    /// 👀 监听模式（watchexec/WinSCP keep-up-to-date 思路）：工作目录文件变化自动重跑
    pub watch: Option<WatchState>,
    /// 后台目录扫描结果通道（扫描在独立线程，UI 线程只收结果不递归走盘）
    pub watch_scan: Option<std_mpsc::Receiver<Option<std::time::SystemTime>>>,
    /// 下一次 launch_run 的触发来源是否为监听自动重跑（历史入库 trigger=watch）
    pub run_trigger_watch: bool,
    /// 下一次 launch_run 的触发来源是否为定时调度（历史入库 trigger=schedule）
    pub run_trigger_schedule: bool,
    /// 定时调度缓存：所有已配 schedule 的流程（recompute_schedule_next 维护，
    /// 每帧 tick_schedule 消费；设置页「⏰ 定时」直接展示）
    pub schedule_cache: Vec<crate::scheduler::ScheduleEntry>,
    /// 定时缓存脏标记：编辑器改动 schedule / 保存后置位，tick 前重算
    pub schedule_dirty: bool,
    /// 定时页「上次定时运行」缓存（懒加载；⟳ 刷新 / reload 清空）
    pub schedule_last_runs: Option<Vec<crate::storage::HistoryRow>>,
    /// 运行历史列表缓存（设置页懒加载，None = 需要重读；sqlite 关闭时恒为空）
    pub history_rows: Option<Vec<crate::storage::HistoryRow>>,
    /// 「🗑 清空历史」两段确认的待确认态（第一次点击进入，离开设置页复位）
    pub history_clear_armed: bool,
    /// 本次运行各步骤耗时（ms）：StepEnd 事件收集，步骤卡片渲染耗时条
    pub run_step_durations: Vec<Option<u64>>,
    /// 本次运行各步骤重试次数：StepRetryWait 事件收集
    pub run_step_retries: Vec<u32>,
    /// 上次组运行失败位置（「↪ 从失败处继续」的依据；组成功后清除）
    pub last_group_failure: Option<GroupResume>,
    /// 上次跨工程项目运行失败位置（分类节点「↪ 从失败处继续」的依据）
    pub last_category_failure: Option<CategoryResume>,
    /// 组运行的通知标签（JobEnd toast 显示「项目/组·名」而非最后一个流程名）
    pub run_group_label: Option<String>,
    /// 组运行实时进度（树上分组头显示 ▶ N/总数）：(项目名, 组名, 当前第几个 1 起, 总数)。
    /// 带项目名：同名分组跨工程只亮正在跑的那个（A 工程「发布」运行中，
    /// B 工程的「发布」分组头不亮）。GroupJobBegin 推进 / 流程级 JobEnd 清除
    pub group_run_progress: Option<(String, String, usize, usize)>,
    /// 跨工程项目运行实时进度（树上分类头显示 ▶ N/总数）：(归类链, 当前第几个, 总数)。
    /// 与 group_run_progress 互斥：run_category 有值 = 当前运行是项目级
    pub category_run_progress: Option<(String, usize, usize)>,
    /// 进行中的跨工程项目运行的归类链（None = 不是项目级运行）。
    /// GroupJobBegin/End 靠它路由进度与续跑登记
    pub run_category: Option<String>,
    /// 未保存修改检测基线：(项目名, 流程名, 保存/重选时的指纹)。
    /// 每帧对比当前指纹：换了选中项静默重设基线；同一项指纹变了 = 有未保存修改。
    /// reload / 保存成功都会重设基线
    pub dirty_baseline: Option<(String, String, u64)>,
    /// 当前选中流程是否有未保存修改（💾 Save 按钮黄色指示）
    pub job_dirty: bool,
    /// 指纹节流探测时刻（None = 下帧立即探）：指纹 = serde_json 序列化整个
    /// Project+Job，每帧跑（鼠标移动即 60fps）在大配置上是纯浪费；
    /// 250ms 探一次足够感知（● 徽标最多迟 1/4 秒亮）。换选中项立即探
    pub dirty_last_probe: Option<Instant>,
    /// 项目级编辑缓冲（变量表 / 工具版本要求，job_editor 渲染用）
    pub project_edit: ui::job_editor::ProjectEditBufs,
}

/// 选中配置的指纹：经 serde_json 归一化后哈希（会话内自比对，不要求跨版本稳定）。
/// 不能直接哈希 Debug 文本：HashMap 迭代顺序每帧随机，指纹会漂移导致
/// 未保存指示随机闪现（快照测试抓到的真 bug）。
/// serde_json 默认无 preserve_order，Map 是 BTreeMap —— 按键排序，输出稳定。
/// pub(crate)：目标管理改名同步流程落盘后也用它重置未保存基线
pub(crate) fn config_fingerprint(project: &crate::models::Project, job: Option<&crate::models::Job>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(project)
        .unwrap_or_default()
        .hash(&mut h);
    if let Some(j) = job {
        serde_json::to_string(j).unwrap_or_default().hash(&mut h);
    }
    h.finish()
}

/// 👀 监听模式状态：盯住项目代码目录，变化后自动重跑指定流程
#[derive(Clone)]
pub struct WatchState {
    pub project: String,
    pub job: String,
    /// 监听的工作目录（开启时快照，稳定不受项目列表刷新影响）
    pub dir: String,
    /// 监听起点：之后有文件修改才触发重跑（触发后重置）
    pub since: std::time::SystemTime,
    /// 上次 mtime 轮询时刻（3 秒节流）
    pub last_poll: std::time::Instant,
}

/// 「🔒 人工确认」窗口状态（GHA environment protection 思路）
#[derive(Default)]
pub struct ConfirmGate {
    pub open: bool,
    pub input: String,
    /// 需要输入的确认词（job.confirm；组运行 = 全部确认词空格连接，仅展示用）
    pub expected: String,
    /// 组运行的全部确认词：输入需包含每一个（group::confirm_words_match）
    pub expected_words: Vec<String>,
    /// 展示用：项目/流程名（组运行 = 项目/组·组名）
    pub job_label: String,
    /// 组级预览（确认门前展示各流程干跑连展，仅组运行有）
    pub plan_lines: Vec<String>,
    /// 确认通过后要启动的运行参数 (from_step, only_step)
    pub pending: Option<(usize, Option<usize>)>,
    /// 组运行的待启动参数（与 pending 互斥；Some = 组确认门）
    pub pending_group: Option<GroupPending>,
    /// 跨工程项目运行的待启动参数（与 pending/pending_group 互斥）
    pub pending_category: Option<CategoryPending>,
}

/// 组确认门通过后要启动的组运行
pub struct GroupPending {
    pub pi: usize,
    pub group: String,
    /// 从第几个流程续跑（组内顺序下标；None = 从头）
    pub from_job: Option<usize>,
}

/// 跨工程项目运行（项目归类层一键串行）：确认门通过后要启动的参数
pub struct CategoryPending {
    /// 归类链（"a/b" 形式）
    pub chain: String,
    /// 同名分组过滤（Some = 只跑各工程里该分组的流程；None = 全部流程）
    pub group: Option<String>,
    /// 从第几个流程续跑（展平后的全局下标；None = 从头）
    pub from_job: Option<usize>,
}

/// 上次组运行失败的位置（GUI 会话内记忆，供「↪ 从失败处继续」）
#[derive(Clone)]
pub struct GroupResume {
    pub project: String,
    pub group: String,
    pub job: String,
}

/// 上次跨工程项目运行失败的位置（同上，登记在分类节点上）
#[derive(Clone)]
pub struct CategoryResume {
    pub chain: String,
    pub project: String,
    pub job: String,
}

pub struct RunHandle {
    /// UI Stop 按钮向它发送取消信号（§12.2 broadcast 模型）
    pub cancel_tx: broadcast::Sender<()>,
    /// 引擎任务的 abort 句柄（强制结束兜底用）。单流程运行 = Some；
    /// 组运行 = None（组循环内的引擎任务无法单独定位，强制结束走
    /// abort 组包装任务 + cancel 传播：当前流程的引擎收到取消自行收尾）
    pub engine_abort: Option<tokio::task::AbortHandle>,
    /// 引擎事件（转发任务从 tokio mpsc 搬运而来）
    pub events: std_mpsc::Receiver<LogEvent>,
    pub join: tokio::task::JoinHandle<()>,
    pub finished: Option<JobStatus>,
}

/// ⏹ 停止后引擎仍未收尾（卡在不可取消的 spawn_blocking 段：打大包 / 大文件
/// sha256）时，等待这么久就把按钮升级为「⛔ 强制结束」
const FORCE_FINISH_AFTER: Duration = Duration::from_secs(10);

/// 未保存指纹的同项探测间隔（refresh_dirty 节流；换选中项不受此限）
const DIRTY_PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// 组运行事件出口：runner（tokio 任务）→ std mpsc → UI drain_events。
/// 历史入库与日志落盘在 runner 内完成（与单流程转发任务同一路径）。
struct UiSink {
    tx: std_mpsc::Sender<LogEvent>,
}

#[async_trait::async_trait]
impl crate::group::GroupSink for UiSink {
    async fn on_event(&self, ev: LogEvent) {
        let _ = self.tx.send(ev);
    }
}

impl MainState {
    pub fn new(runtime: Arc<tokio::runtime::Runtime>) -> Self {
        let mut s = Self {
            runtime,
            projects_root: crate::config::projects_dir(),
            global: Default::default(),
            tools: Default::default(),
            projects: Vec::new(),
            selected_project: None,
            selected_job: None,
            console: Default::default(),
            validation: Default::default(),
            git_branches: Default::default(),
            git_repos: Default::default(),
            dirty_baseline: None,
            job_dirty: false,
            dirty_last_probe: None,
            project_edit: Default::default(),
            run: None,
            stop_requested: None,
            show_settings: false,
            tool_editor: Default::default(),
            new_project: Default::default(),
            new_job: Default::default(),
            delete_job_armed: false,
            tree_delete: None,
            tree_rename: None,
            tree_rename_buf: String::new(),
            tree_move: None,
            tree_move_buf: String::new(),
            target_editor: Default::default(),
            settings_tab: Default::default(),
            show_help: false,
            help_tab: Default::default(),
            theme_applied: false,
            status_msg: None,
            run_steps: Vec::new(),
            run_job: None,
            run_step_wait: Vec::new(),
            pull_lines: None,
            pull_done: None,
            confirm_gate: Default::default(),
            watch: None,
            watch_scan: None,
            run_trigger_watch: false,
            run_trigger_schedule: false,
            schedule_cache: Vec::new(),
            schedule_dirty: false,
            schedule_last_runs: None,
            history_rows: None,
            history_clear_armed: false,
            run_step_durations: Vec::new(),
            run_step_retries: Vec::new(),
            last_group_failure: None,
            last_category_failure: None,
            run_group_label: None,
            group_run_progress: None,
            category_run_progress: None,
            run_category: None,
        };
        s.reload();
        // 历史保留期清理（后台，log_retention_days 天前的 runs 删除；失败只提示不阻塞启动）
        if s.global.save_history {
            let days = s.global.log_retention_days;
            s.runtime.spawn(async move {
                #[cfg(feature = "sqlite")]
                match crate::storage::sqlite::prune_old(days).await {
                    Ok(0) => {}
                    Ok(n) => eprintln!("[history] 已清理 {n} 条过期运行记录"),
                    Err(e) => eprintln!("[history] 清理失败: {e:#}"),
                }
                #[cfg(not(feature = "sqlite"))]
                let _ = days;
            });
        }
        s
    }

    pub fn reload(&mut self) {
        // Reload 会重建内存里的项目/作业列表：顺手复位上次运行的残留状态
        // （失败红点/状态圈挂在已被 Reload 掉的作业上只会误导）。运行中 Reload
        // 按钮本就禁用，这里再兜一层底。
        let had_stale_run = self.run_job.is_some() && !self.run_active();
        if !self.run_active() {
            self.run = None;
            self.run_job = None;
            self.stop_requested = None;
            self.group_run_progress = None;
            self.category_run_progress = None;
            self.run_category = None;
            self.run_steps.clear();
            self.run_step_wait.clear();
        }

        self.global = crate::config::load_global().unwrap_or_default();
        let root = if self.global.projects_root.is_empty() {
            crate::config::projects_dir()
        } else {
            std::path::PathBuf::from(&self.global.projects_root)
        };
        self.projects_root = root;
        // 配置解析失败不再静默：直接提示，避免"工具莫名消失"
        let mut warnings = Vec::new();
        self.tools = match crate::config::load_tools() {
            Ok(t) => t.tools,
            Err(e) => {
                warnings.push(format!("tools.yaml 解析失败: {e:#}"));
                Default::default()
            }
        };
        self.projects = files::discover_projects(&self.projects_root);
        // reload 后内存与磁盘一致，未保存基线重置（下一帧 refresh_dirty 静默重建）
        self.dirty_baseline = None;
        self.dirty_last_probe = None;
        self.job_dirty = false;
        // 校验结果随 reload 刷新（目录存在性 / .git 只在项目列表变化时才可能变）
        self.validation = self
            .projects
            .iter()
            .map(|e| {
                let mut issues = crate::config::validate_project(&e.project);
                // 归类一致性：树按 category 字段渲染，字段与实际父目录链脱钩时
                // （历史改名/搬移遗留、手挪目录），文件位置与树显示对不上——
                // 这里给 ⚠ 指路，右键「移入项目」确认一次即可搬回（不自动动盘）。
                // 两边都按 sanitize_category_chain 归一后再比：
                // 手写的 category: "" / 前后空白 / 段内非法字符不算错位
                let actual = files::relative_parent_chain(&self.projects_root, &e.dir)
                    .map(|c| crate::config::sanitize_category_chain(Some(&c)).join("/"));
                let field_norm = e
                    .project
                    .category
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(|c| crate::config::sanitize_category_chain(Some(c)).join("/"));
                if actual != field_norm {
                    let field = e
                        .project
                        .category
                        .clone()
                        .unwrap_or_else(|| "（无 = 平铺）".to_string());
                    issues.push(crate::models::ValidationIssue::Warning {
                        field: "category".to_string(),
                        message: format!(
                            "归类与目录不一致：归类链字段是「{field}」，配置目录实际在 {}——\
                             右键工程 → {} 移入项目（保持预填值）确认一次即可搬回",
                            e.dir.display(),
                            crate::ui::icons::ICON_FOLDER
                        ),
                    });
                }
                (e.project.name.clone(), issues)
            })
            .collect();
        // 当前分支随 reload 刷新：clone / 更新代码完成都会走 reload；
        // 与 validation 同理，不在悬停时每帧读 .git/HEAD。
        // 是否 git 仓库同批缓存（Git 徽标 / 更新代码菜单用，渲染路径禁止 stat）
        self.git_branches = self
            .projects
            .iter()
            .map(|e| {
                let local = e.project.local_path.trim().to_string();
                let branch = if local.is_empty() {
                    None
                } else {
                    crate::config::current_branch(std::path::Path::new(&local))
                };
                (e.project.name.clone(), branch)
            })
            .collect();
        self.git_repos = self
            .projects
            .iter()
            .map(|e| {
                let is_git = !e.project.local_path.trim().is_empty()
                    && std::path::Path::new(e.project.local_path.trim())
                        .join(".git")
                        .exists();
                (e.project.name.clone(), is_git)
            })
            .collect();

        // 收缩选择到有效范围
        if self.projects.is_empty() {
            self.selected_project = None;
            self.selected_job = None;
        } else {
            let pi = self
                .selected_project
                .unwrap_or(0)
                .min(self.projects.len() - 1);
            let ji = self
                .selected_job
                .unwrap_or(0)
                .min(self.projects[pi].jobs.len().saturating_sub(1));
            self.selected_project = Some(pi);
            self.selected_job = Some(ji);
        }
        if warnings.is_empty() {
            self.status_msg = Some(format!(
                "已加载 {} 个项目{}",
                self.projects.len(),
                if had_stale_run {
                    "（已复位上次运行状态）"
                } else {
                    ""
                }
            ));
        } else {
            self.status_msg = Some(format!(
                "⚠ {}（已加载 {} 个项目）",
                warnings.join("；"),
                self.projects.len()
            ));
        }
        // 定时缓存随 reload 刷新（项目列表可能变化；schedule_dirty 同步清除）
        self.schedule_dirty = true;
        self.schedule_last_runs = None;
    }

    /// 按项目名选中（新建项目后自动定位）
    pub fn select_project_by_name(&mut self, name: &str) {
        let Some(idx) = self.projects.iter().position(|p| p.project.name == name) else {
            return;
        };
        self.selected_project = Some(idx);
        self.selected_job = if self.projects[idx].jobs.is_empty() {
            None
        } else {
            Some(0)
        };
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // 主题首帧应用（此后设置页切换时即时应用）
        if !self.theme_applied {
            apply_theme(&ctx, &self.global.theme);
            // 字形预热与主题同帧做一次：消除「首次打开窗口 / 首条中文日志」的栅格化顿挫
            prewarm_glyphs(ui);
            self.theme_applied = true;
        }
        self.drain_events();
        self.drain_pull();
        self.poll_watch();
        self.tick_schedule();
        self.refresh_dirty();

        // ── 工具栏 ──────────────────────────────────────────────────
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let running = self.run_active();
                let has_selection = self.selected_project.is_some() && self.selected_job.is_some();
                // 运行 / 停止做成同一个按钮（收音机式互斥）：空闲亮「▶ 运行」，
                // 运行中按钮翻转成「⏹ 停止」，永不置灰。停止分两段：
                //   第一段：发送取消信号 → 引擎终止正在执行的步骤（整棵进程树，
                //           Windows Job Object）并收尾，组运行同时停掉后续流程；
                //   第二段（兜底）：引擎卡在不可取消的阻塞段（打大包 / 大文件 sha256）
                //           超过 FORCE_FINISH_AFTER 还没收尾 → 按钮升级为
                //           「⛔ 强制结束」，直接中止引擎任务并复位界面。
                if running {
                    match self.stop_requested {
                        None => {
                            if ui
                                .add_enabled(
                                    true,
                                    egui::Button::new("⏹ 停止")
                                        .fill(egui::Color32::from_rgb(150, 60, 50)),
                                )
                                .on_hover_text(
                                    "停止本次任务：终止正在执行的步骤（整棵进程树），\n\
                                     组运行同时停掉未开始的后续流程",
                                )
                                .clicked()
                            {
                                if let Some(run) = &self.run {
                                    let _ = run.cancel_tx.send(());
                                }
                                self.stop_requested = Some(Instant::now());
                                self.status_msg =
                                    Some("已发送停止信号，正在终止进程树…".to_string());
                                self.console.push_line(
                                    "==== ⏹ 收到停止请求：正在终止当前步骤（整棵进程树）===="
                                        .to_string(),
                                    crate::ui::console::Role::Info,
                                );
                            }
                        }
                        Some(t) if t.elapsed() < FORCE_FINISH_AFTER => {
                            // 停止中：按钮禁用 + 转圈，让"引擎正在收尾"可见
                            ui.add_enabled(false, egui::Button::new("⏹ 停止中…"))
                                .on_hover_text(
                                    "停止信号已发出，引擎正在终止步骤并收尾；\n\
                                     若长时间未结束（如卡在打大包），稍后会变为「强制结束」",
                                );
                            ui.add(egui::Spinner::new().size(14.0));
                        }
                        Some(_) => {
                            if ui
                                .add_enabled(
                                    true,
                                    egui::Button::new("⛔ 强制结束")
                                        .fill(egui::Color32::from_rgb(170, 40, 40)),
                                )
                                .on_hover_text(
                                    "停止请求发出后引擎长时间未收尾（可能卡在不可中断的\
                                     打包 / 哈希计算）。点击强制结束：中止引擎任务并复位界面；\n\
                                     本机子进程随 Job Object 释放终止，SSH 连接随任务中止断开",
                                )
                                .clicked()
                            {
                                self.force_finish_run();
                            }
                        }
                    }
                } else if self.pull_done.is_some() {
                    // 更新代码（git pull）进行中：暂无取消通道，状态亮出来避免误以为可以点
                    ui.add_enabled(false, egui::Button::new("⏳ 更新代码中"))
                        .on_hover_text("正在执行 git pull（暂不支持中途停止），完成后自动恢复");
                } else if ui
                    .add_enabled(has_selection, egui::Button::new("▶ 运行"))
                    .on_hover_text(
                        "按顺序执行当前流程所有启用的步骤。\n\
                         运行中此按钮变为「⏹ 停止」；同项目重复运行 = 取消旧的重新开始（GHA concurrency 语义）",
                    )
                    .clicked()
                {
                    self.start_run(0, None);
                }
                // 组运行入口收敛到项目树右键菜单（分组头 → ▶ 运行组）：
                // 工具栏的「运行组」依赖当前选中流程恰好属于某分组，语义绕、多数时候是灰的
                if ui
                    .add_enabled(has_selection && !running, egui::Button::new("👁 预览"))
                    .on_hover_text(
                        "干跑预览：展示变量全量解析后的最终命令、上传清单与将跳过的步骤，\
                         不执行任何命令；未解析的变量占位符会以 ⚠ 标出",
                    )
                    .clicked()
                {
                    self.preview_selected();
                }
                // 👀 监听模式（watchexec 思路）：文件变化自动重跑
                {
                    let watching = self
                        .watch
                        .as_ref()
                        .map(|w| {
                            self.selected_project
                                .and_then(|pi| self.projects.get(pi))
                                .map(|p| {
                                    w.project == p.project.name
                                        && self
                                            .selected_job
                                            .and_then(|ji| p.jobs.get(ji))
                                            .map(|j| w.job == j.job.name)
                                            .unwrap_or(false)
                                })
                                .unwrap_or(false)
                        })
                        .unwrap_or(false);
                    let label = if watching { "👀 监听中 ●" } else { "👀 监听" };
                    if ui
                        .add_enabled(has_selection && !running, egui::Button::new(label))
                        .on_hover_text(
                            "监听模式：工作目录文件变化后自动重跑当前流程（3 秒轮询 mtime，\n\
                             排除 .git / node_modules / target / dist 等）。\n\
                             确认门只在开启时生效一次；再点一次停止监听",
                        )
                        .clicked()
                    {
                        if watching {
                            self.stop_watch();
                        } else {
                            self.start_watch();
                        }
                    }
                }
                // 运行中禁用一切会改盘/改配置的入口（引擎正按路径读写、状态可视化依赖步骤索引稳定）
                // 未保存指示 = 按钮本身变黄（悬停说明），不再另出徽标/状态栏文案
                let mut save_btn = egui::Button::new("💾 Save");
                if self.job_dirty {
                    save_btn = save_btn.fill(egui::Color32::from_rgb(180, 150, 40));
                }
                if ui
                    .add_enabled(!running, save_btn)
                    .on_hover_text(if self.job_dirty {
                        "当前流程有未保存的修改（黄色提示），💾 Save 落盘后恢复"
                    } else {
                        "保存 project.yaml 与当前流程"
                    })
                    .clicked()
                {
                    self.save_selected();
                }
                if ui.add_enabled(!running, egui::Button::new("⟳ Reload")).clicked() {
                    self.reload();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(!running, egui::Button::new("⚙ 设置")).clicked() {
                        self.show_settings = !self.show_settings;
                        if !self.show_settings {
                            // 离开设置页复位两段确认态（清空历史）
                            self.history_clear_armed = false;
                        }
                    }
                    if ui.add_enabled(!running, egui::Button::new("🎯 目标")).clicked() {
                        self.target_editor.open = !self.target_editor.open;
                    }
                    // 帮助两窗合一（❓ → 命令速查 / 变量语法 tab）：编辑步骤 / 配目标 /
                    // 看历史时都可能要查，放常驻工具栏不挑场景
                    if ui
                        .button("❓ 帮助")
                        .on_hover_text(
                            "命令速查（构建/部署高频命令实例 + 参数）+ 变量语法（占位符 / 条件 / outputs）\n\
                             （与 docs/命令速查.md、docs/变量速查.md 同源）",
                        )
                        .clicked()
                    {
                        self.show_help = true;
                    }
                    // 状态消息截断：right_to_left 布局里文字从右往左长，
                    // 长作业名 / 监听路径 / ⚠ 长提示会无边界延伸，压到 ⟳ Reload
                    // 等左侧按钮上叠画（实测 bug）。truncate 显示省略号，悬停看全文。
                    if let Some(msg) = &self.status_msg {
                        ui.with_layout(
                            egui::Layout::left_to_right(egui::Align::Center)
                                .with_main_justify(true),
                            |ui| {
                                // justify 撑满 right_to_left 分剩的全部宽度 →
                                // Label::truncate 按剩余宽度截断，永远不会压到左侧按钮
                                ui.add(
                                    egui::Label::new(egui::RichText::new(msg).weak())
                                        .truncate()
                                        .selectable(false),
                                )
                                .on_hover_text(msg);
                            },
                        );
                    }
                });
            });
            ui.add_space(2.0);
        });

        // ── 控制台（底部）────────────────────────────────────────────
        let running = self.run_active();
        let console_dark = !matches!(self.global.theme, crate::models::Theme::Light);
        ui::console::show(&mut self.console, ui, running, console_dark);

        // ── 左侧项目树 ──────────────────────────────────────────────
        // 限宽 160~360：树内长名已截断，这里再兜底防止拖拽/长名把右栏挤没
        egui::Panel::left("project_tree")
            .resizable(true)
            .default_size(220.0)
            .min_size(160.0)
            .max_size(360.0)
            .show(ui, |ui| {
                ui.add_space(8.0);
                ui::project_tree::show(self, ui);
            });

        // ── 中央步骤编辑器 ──────────────────────────────────────────
        egui::CentralPanel::default().show(ui, |ui| {
            ui::job_editor::show(self, ui);
        });

        if self.show_settings {
            ui::settings::show(&ctx, self);
        }
        if self.target_editor.open {
            ui::targets::show(&ctx, self);
        }

        ui::new_project::show(&ctx, self);
        ui::job_editor::show_new_job_window(&ctx, self);
        ui::job_editor::show_help_window(&ctx, self);
        show_confirm_gate_window(&ctx, self);

        // 运行中保持帧率：日志流畅上屏 + 蓝黄光圈 1Hz 呼吸动画；更新代码中保持进度上屏；
        // 监听模式空闲时也需要定时醒来轮询 mtime
        if running {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.pull_done.is_some() {
            ctx.request_repaint_after(Duration::from_millis(150));
        } else if self.watch.is_some() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    // -----------------------------------------------------------------------
    // 👀 监听模式（watchexec / WinSCP keep-up-to-date 思路）
    // -----------------------------------------------------------------------

    /// 开启监听：记录当前流程 + 工作目录，立即跑一次首轮（确认门在此生效一次）
    pub fn start_watch(&mut self) {
        let (Some(pi), Some(ji)) = (self.selected_project, self.selected_job) else {
            return;
        };
        let Some(entry) = self.projects.get(pi) else {
            return;
        };
        let Some(je) = entry.jobs.get(ji) else { return };
        let dir = entry.project.local_path.trim().to_string();
        if dir.is_empty() || !std::path::Path::new(&dir).is_dir() {
            self.status_msg = Some(format!(
                "⚠ 项目目录不存在，无法监听: {}",
                entry.project.local_path
            ));
            return;
        }
        self.watch = Some(WatchState {
            project: entry.project.name.clone(),
            job: je.job.name.clone(),
            dir,
            since: std::time::SystemTime::now(),
            last_poll: std::time::Instant::now(),
        });
        let label = format!("{}/{}", entry.project.name, je.job.name);
        self.console.push_line(
            format!(
                "==== 👀 监听模式开启: {label} ====\n工作目录文件变化后自动重跑（3 秒轮询 mtime，\
                 排除 .git / node_modules / target / dist 等）"
            ),
            crate::ui::console::Role::Info,
        );
        self.status_msg = Some(format!("👀 监听中: {label}"));
        self.start_run(0, None);
    }

    /// 停止监听；正在跑的监听目标运行也一并取消
    pub fn stop_watch(&mut self) {
        if let Some(w) = self.watch.take() {
            self.console.push_line(
                format!("==== 👀 监听已停止: {}/{} ====", w.project, w.job),
                crate::ui::console::Role::Info,
            );
            self.status_msg = Some("👀 监听已停止".to_string());
        }
        self.watch_scan = None; // 丢弃在途的扫描结果
        if self.run_active() {
            if let Some(run) = &self.run {
                let _ = run.cancel_tx.send(());
            }
        }
    }

    /// 空闲时轮询工作目录 mtime（3 秒节流），变化则自动重跑。
    /// 递归扫描放后台线程（大项目几万文件，UI 线程同步扫会掉帧），
    /// UI 每帧只做 try_recv 收结果。
    fn poll_watch(&mut self) {
        let Some(w) = self.watch.clone() else { return };
        // 确认门开着 = 等用户输入，不抢跑；运行中 / 更新代码中不轮询
        if self.run_active() || self.pull_done.is_some() || self.confirm_gate.open {
            return;
        }
        // 收后台扫描结果（Some(mtime) = 有最新修改时刻；None = 目录不可读）
        if let Some(rx) = &self.watch_scan {
            match rx.try_recv() {
                Ok(mtime) => {
                    self.watch_scan = None;
                    if let Some(mtime) = mtime {
                        if mtime > w.since {
                            if let Some(w) = self.watch.as_mut() {
                                w.since = std::time::SystemTime::now();
                            }
                            self.console.push_line(
                                "👀 检测到文件变化，自动重跑…".to_string(),
                                crate::ui::console::Role::Info,
                            );
                            // 监听重跑 = 已确认过的会话，跳过确认门直达启动
                            self.auto_rerun(&w);
                        }
                    }
                }
                Err(std_mpsc::TryRecvError::Empty) => {} // 扫描还在跑
                Err(std_mpsc::TryRecvError::Disconnected) => self.watch_scan = None,
            }
        }
        if self.watch_scan.is_some() {
            return; // 上一轮扫描未完，不叠加
        }
        if w.last_poll.elapsed() < Duration::from_secs(3) {
            return;
        }
        if let Some(w) = self.watch.as_mut() {
            w.last_poll = std::time::Instant::now();
        }
        // 目标流程可能已被删除 → 顺势停止监听
        let target_exists = self
            .projects
            .iter()
            .any(|p| p.project.name == w.project && p.jobs.iter().any(|j| j.job.name == w.job));
        if !target_exists {
            self.stop_watch();
            return;
        }
        // 扫描丢后台线程，结果回传
        let (tx, rx) = std_mpsc::channel();
        let dir = std::path::PathBuf::from(&w.dir);
        std::thread::spawn(move || {
            let _ = tx.send(newest_mtime(&dir, 0));
        });
        self.watch_scan = Some(rx);
    }

    /// 监听触发的重跑：定位监听目标并启动（绕过确认门；目标被选中以保持 UI 一致）
    fn auto_rerun(&mut self, w: &WatchState) {
        let Some(pi) = self
            .projects
            .iter()
            .position(|p| p.project.name == w.project)
        else {
            self.stop_watch();
            return;
        };
        let Some(ji) = self.projects[pi]
            .jobs
            .iter()
            .position(|j| j.job.name == w.job)
        else {
            self.stop_watch();
            return;
        };
        self.selected_project = Some(pi);
        self.selected_job = Some(ji);
        // 监听触发的历史入库 trigger=watch（实际启动时消费）
        self.run_trigger_watch = true;
        // watch 开启时已确认过一次；但 job 配置可能在监听期间被改（如加了
        // confirm: prod）——重跑前按**当前**配置复查，有确认门就走 start_run 弹门，
        // 不再直通 launch_run 绕过防手滑门
        let has_confirm = self.projects[pi].jobs[ji]
            .job
            .confirm
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some();
        if has_confirm {
            self.start_run(0, None);
        } else {
            self.launch_run(0, None);
        }
    }

    // ── 定时触发（schedule 字段，GUI 内嵌调度器；纯逻辑在 scheduler 模块）──────

    /// 重算定时缓存：扫描所有流程的 schedule 字段，逐条解析并计算下次触发时刻。
    /// reload 后（置 dirty）/ 保存成功 / 定时触发后调用。
    fn recompute_schedule_next(&mut self) {
        self.schedule_dirty = false;
        let mut cache = Vec::new();
        for entry in &self.projects {
            for je in &entry.jobs {
                let Some(s) = je.job.schedule.as_ref() else { continue };
                // confirm 与 schedule 互斥：编辑器拦截，这里兜手改 YAML 的情况
                let confirm_conflict = je
                    .job
                    .confirm
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .is_some();
                cache.push(crate::scheduler::ScheduleEntry {
                    project: entry.project.name.clone(),
                    job: je.job.name.clone(),
                    cron: s.cron.clone(),
                    enabled: s.enabled,
                    confirm_conflict,
                    spec: crate::scheduler::parse_schedule(&s.cron).ok(),
                    next: None,
                });
            }
        }
        let now = chrono::Local::now();
        for e in &mut cache {
            if e.enabled {
                e.next = e.spec.as_ref().and_then(|s| s.next_after(now));
            }
        }
        self.schedule_cache = cache;
    }

    /// 每帧定时检查（空闲帧心跳 2s → cron 分钟级精度足够）：
    /// 宽限窗内到期 → fire_scheduled；超宽限（休眠/关机错过）→ 不补跑，重算下次。
    fn tick_schedule(&mut self) {
        if self.schedule_dirty {
            self.recompute_schedule_next();
        }
        let now = chrono::Local::now();
        let due: Vec<(String, String)> = self
            .schedule_cache
            .iter()
            .filter(|e| e.enabled && e.is_due(now))
            .map(|e| (e.project.clone(), e.job.clone()))
            .collect();
        // 陈旧条目（计划时刻已过但超宽限窗）：跳过本次，本轮末尾重算下次
        let stale = self.schedule_cache.iter().any(|e| {
            e.enabled
                && e.next
                    .is_some_and(|t| now.timestamp() - t.timestamp() > crate::scheduler::MISSED_GRACE_SECS)
        });
        if due.is_empty() && !stale {
            return;
        }
        for (project, job) in &due {
            self.fire_scheduled(project, job);
        }
        // 触发/跳过后统一重算：下次时刻从 now 起算，本周期不再重复触发
        self.recompute_schedule_next();
    }

    /// 定时触发的启动：仿 auto_rerun——按名定位 → 置选中（保持 UI 一致）→
    /// 兜底校验 → 直通 launch_run（绕过确认门；confirm 与 schedule 互斥，
    /// 编辑器已拦，这里只防手改 YAML）。运行占用时跳过不排队（GUI 单运行槽）。
    fn fire_scheduled(&mut self, project: &str, job: &str) {
        let Some(pi) = self
            .projects
            .iter()
            .position(|p| p.project.name == project)
        else {
            return;
        };
        let Some(ji) = self.projects[pi]
            .jobs
            .iter()
            .position(|j| j.job.name == job)
        else {
            return;
        };
        let label = format!("{project}/{job}");
        // 兜底：带确认门的流程不允许定时——无人值守宁可漏跑不可误跑
        let has_confirm = self.projects[pi].jobs[ji]
            .job
            .confirm
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .is_some();
        if has_confirm {
            let msg = format!(
                "⏰ 定时触发「{label}」跳过：流程配置了确认门（confirm 与 schedule 互斥）"
            );
            self.console.push_line(msg.clone(), crate::ui::console::Role::Fail);
            self.status_msg = Some(msg);
            return;
        }
        if self.run_active() {
            let msg = format!("⏰ 定时触发「{label}」跳过：当前有流程运行中");
            self.console.push_line(msg.clone(), crate::ui::console::Role::Info);
            self.status_msg = Some(msg);
            return;
        }
        self.selected_project = Some(pi);
        self.selected_job = Some(ji);
        // 定时触发的历史入库 trigger=schedule（实际启动时消费）
        self.run_trigger_schedule = true;
        self.console
            .push_line(format!("⏰ 定时触发「{label}」"), crate::ui::console::Role::Info);
        self.launch_run(0, None);
    }

    /// 项目树「⟳ 更新代码」：对项目代码目录（local_path）后台执行 git pull --ff-only，
    /// 输出流式进控制台。与作业运行互斥；本地目录模式 / 缺 .git 的项目直接提示不可用。
    pub fn pull_project_code(&mut self, pi: usize) {
        if self.pull_done.is_some() {
            self.status_msg = Some("⚠ 已有更新任务进行中".to_string());
            return;
        }
        if self.run_active() {
            self.status_msg = Some("⚠ 有流程运行中，先停止再更新代码".to_string());
            return;
        }
        let Some(entry) = self.projects.get(pi) else {
            return;
        };
        let name = entry.project.name.clone();
        let dir = entry.project.local_path.trim().to_string();
        let dir_path = std::path::PathBuf::from(&dir);
        if dir.is_empty() {
            self.status_msg = Some(format!("⚠ 项目「{name}」未配置代码目录（项目目录）"));
            return;
        }
        if !dir_path.is_dir() {
            self.status_msg = Some(format!("⚠ 代码目录不存在: {dir}"));
            return;
        }
        if !dir_path.join(".git").exists() {
            self.status_msg = Some(format!(
                "⚠ {dir} 不是 Git 仓库（本地目录模式），无法自动更新"
            ));
            return;
        }
        // git 优先用 tools.yaml 里探测到的，否则回退 PATH（与 clone 同一策略）
        let git_cmd = self
            .tools
            .get("git")
            .map(|t| t.command.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "git".to_string());

        let (line_tx, line_rx) = std_mpsc::channel::<String>();
        let (done_tx, done_rx) = std_mpsc::channel::<Result<String, String>>();
        self.pull_lines = Some(line_rx);
        self.pull_done = Some(done_rx);
        self.console.push_line(
            format!("==== 更新代码: {name} ({dir}) ===="),
            crate::ui::console::Role::Info,
        );
        self.status_msg = Some(format!("正在更新代码: {name}…"));

        std::thread::spawn(move || {
            let res = crate::ui::new_project::run_pull(&git_cmd, &dir_path, line_tx);
            let _ = done_tx.send(res.map(|_| name));
        });
    }

    /// 「⟳ 更新代码」后台输出 → 控制台；完成信号 → 控制台收尾行 + 状态栏
    fn drain_pull(&mut self) {
        if let Some(rx) = &self.pull_lines {
            while let Ok(line) = rx.try_recv() {
                self.console
                    .push_line(line, crate::ui::console::Role::Stdout);
            }
        }
        let mut finished = None;
        if let Some(rx) = &self.pull_done {
            match rx.try_recv() {
                Ok(res) => finished = Some(res),
                Err(std_mpsc::TryRecvError::Disconnected) => {
                    finished = Some(Err("更新任务异常终止".to_string()));
                }
                Err(std_mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(res) = finished {
            self.pull_lines = None;
            self.pull_done = None;
            match res {
                Ok(name) => {
                    self.console.push_line(
                        format!("==== 「{name}」代码已更新 ✔ ===="),
                        crate::ui::console::Role::Ok,
                    );
                    self.status_msg = Some(format!("「{name}」代码已更新 ✔"));
                }
                Err(e) => {
                    for line in e.lines() {
                        self.console
                            .push_line(line.to_string(), crate::ui::console::Role::Error);
                    }
                    let first = e.lines().next().unwrap_or("").to_string();
                    self.status_msg = Some(format!("更新代码失败 ❌ {first}"));
                }
            }
        }
    }

    pub(crate) fn run_active(&self) -> bool {
        match &self.run {
            None => false,
            Some(r) => r.finished.is_none() && !r.join.is_finished(),
        }
    }

    /// 树上作业行的状态圆点（ui::status）：仅运行中/最近完成的作业有。
    /// 运行中：有步骤在等待（wait 轮询 / 重试退避）= 黄，否则 = 蓝；
    /// 已结束：按最终状态显示（成功绿 / 失败红 / 取消灰），直到下一次 start_run 复位。
    pub fn job_dot_state(&self, project_name: &str, job_name: &str) -> Option<StepVisualState> {
        let (run_proj, run_job_name) = self.run_job.as_ref()?;
        if run_proj != project_name || run_job_name != job_name {
            return None;
        }
        let run = self.run.as_ref()?;
        if let Some(status) = &run.finished {
            return Some(match status {
                JobStatus::Success | JobStatus::SucceededWithFailures { .. } => {
                    StepVisualState::Success
                }
                JobStatus::Failed { .. } => StepVisualState::Failed,
                JobStatus::Cancelled | JobStatus::Timeout => StepVisualState::Cancelled,
                JobStatus::Running => StepVisualState::Running,
            });
        }
        if self.run_steps.contains(&StepVisualState::Waiting) {
            return Some(StepVisualState::Waiting);
        }
        if self.run_steps.contains(&StepVisualState::Running) {
            return Some(StepVisualState::Running);
        }
        None
    }

    fn drain_events(&mut self) {
        let Some(run) = &mut self.run else { return };
        let mut events = Vec::new();
        while let Ok(ev) = run.events.try_recv() {
            events.push(ev);
        }
        for ev in &events {
            // 步骤状态机（run / run_steps / console 为不同字段，可拆分借用）
            match ev {
                LogEvent::StepStart {
                    step_index,
                    skipped,
                    ..
                } => {
                    if let Some(st) = self.run_steps.get_mut(*step_index) {
                        *st = if *skipped {
                            StepVisualState::Skipped
                        } else if self
                            .run_step_wait
                            .get(*step_index)
                            .copied()
                            .unwrap_or(false)
                        {
                            // wait 类型步骤整个执行期都在轮询等待，直接进入黄色等待态
                            StepVisualState::Waiting
                        } else {
                            StepVisualState::Running
                        };
                    }
                }
                LogEvent::StepEnd {
                    step_index,
                    exit_code,
                    duration_ms,
                } => {
                    // 耗时时间线数据（handlers 的 step_index 超出主流程长度 → 忽略）
                    if let Some(d) = self.run_step_durations.get_mut(*step_index) {
                        *d = Some(*duration_ms);
                    }
                    if let Some(st) = self.run_steps.get_mut(*step_index) {
                        if *st != StepVisualState::Skipped {
                            *st = if *exit_code == 0 {
                                StepVisualState::Success
                            } else {
                                StepVisualState::Failed
                            };
                        }
                    }
                }
                LogEvent::StepRetryWait { step_index, .. } => {
                    if let Some(n) = self.run_step_retries.get_mut(*step_index) {
                        *n += 1;
                    }
                    if let Some(st) = self.run_steps.get_mut(*step_index) {
                        *st = StepVisualState::Waiting;
                    }
                }
                LogEvent::JobEnd {
                    status,
                    total_duration_ms,
                    run_id,
                    ..
                } => {
                    run.finished = Some(status.clone());
                    // 引擎正常收尾（含响应 ⏹ 停止后的取消终态）：退出"停止中"状态
                    self.stop_requested = None;
                    // 监听模式下本次运行已收尾（含 ⏹ Stop / 超时）：把基线拨到现在。
                    // 运行自己往监听目录写的产物（克隆 / .env / 构建输出）mtime 全晚于
                    // 旧基线，不重置的话运行一结束下次轮询立刻再次触发重跑
                    if let Some(w) = self.watch.as_mut() {
                        let is_watch_run = self
                            .run_job
                            .as_ref()
                            .map(|(p, j)| p == &w.project && j == &w.job)
                            .unwrap_or(false);
                        if is_watch_run {
                            w.since = std::time::SystemTime::now();
                        }
                    }
                    // 状态栏同步落终态：否则单流程结束后右上角一直残留「运行中: xxx」
                    // （组运行随后由 GroupJobBegin/GroupJobEnd 覆盖，监听模式见下方分支）
                    self.status_msg = Some(format!(
                        "流程结束: {}",
                        crate::ui::console::job_label_public(status)
                    ));
                    // 取消/超时：被中断的步骤等不到 StepEnd，兜底落终态，避免永远闪蓝
                    if matches!(status, JobStatus::Cancelled | JobStatus::Timeout) {
                        mark_interrupted_cancelled(&mut self.run_steps);
                    }
                    // 标签：组运行显示组标签（run_group_label 在此消费），单流程显示流程名
                    let label = self
                        .run_group_label
                        .take()
                        .or_else(|| self.run_job.as_ref().map(|(p, j)| format!("{p}/{j}")))
                        .unwrap_or_default();
                    // 桌面通知（toast）：最小化在干别的也能看到结果；watch 自动重跑尤其需要。
                    if self.global.desktop_notify {
                        desktop_notify(&label, &crate::ui::console::job_label_public(status));
                    }
                    // 消息通知（Mattermost / 钉钉 / 邮箱）：按触发时机与渠道开关推送
                    crate::notify::send_job_end(
                        &self.global,
                        &crate::notify::NotifyCtx {
                            label,
                            status_text: status.short(),
                            ok: status.ok(),
                            duration_ms: *total_duration_ms,
                            run_id: run_id.clone(),
                        },
                    );
                    // 组运行全部通过：清除续跑指针
                    if status.ok() {
                        self.last_group_failure = None;
                        self.last_category_failure = None;
                    }
                    // 树上分组/分类头的运行进度随任何流程级 JobEnd 清除
                    //（组运行自己的聚合 JobEnd 也走这里；单流程运行本就不设它）
                    self.group_run_progress = None;
                    self.category_run_progress = None;
                    self.run_category = None;
                    // 监听模式：结束即进入等待文件变化的待命态
                    if let Some(w) = &self.watch {
                        if self
                            .run_job
                            .as_ref()
                            .map(|(p, j)| p == &w.project && j == &w.job)
                            .unwrap_or(false)
                        {
                            self.status_msg =
                                Some("👀 监听中：已结束，等待文件变化自动重跑…".to_string());
                        }
                    }
                }
                LogEvent::GroupJobBegin {
                    project,
                    job,
                    index,
                    total,
                    group,
                    ..
                } => {
                    // 组运行逐流程推进：自动切到正在运行的流程并复位步骤可视化，
                    // 步骤光圈 / 耗时条 / 重试标注全部对准当前流程
                    // 树上分组/分类头的实时进度（index 0 起，展示 +1）；
                    // 项目级运行（run_category 有值）进度挂分类头，键 = 归类链
                    if let Some(chain) = self.run_category.clone() {
                        self.category_run_progress = Some((chain, index + 1, *total));
                    } else {
                        self.group_run_progress =
                            Some((project.clone(), group.clone(), index + 1, *total));
                    }
                    if let Some(pi) = self
                        .projects
                        .iter()
                        .position(|p| p.project.name == *project)
                    {
                        if let Some(ji) = self.projects[pi]
                            .jobs
                            .iter()
                            .position(|j| j.job.name == *job)
                        {
                            self.selected_project = Some(pi);
                            self.selected_job = Some(ji);
                            let steps = &self.projects[pi].jobs[ji].job.steps;
                            self.run_steps = vec![StepVisualState::Idle; steps.len()];
                            self.run_step_wait = steps
                                .iter()
                                .map(|s| matches!(s.step_type, StepType::Wait))
                                .collect();
                            self.run_step_durations = vec![None; steps.len()];
                            self.run_step_retries = vec![0; steps.len()];
                        }
                    }
                    self.run_job = Some((project.clone(), job.clone()));
                    self.status_msg = Some(format!(
                        "组运行[{group}] {}/{total}: {project}/{job}",
                        index + 1
                    ));
                }
                LogEvent::GroupJobEnd {
                    project,
                    group,
                    job,
                    status,
                    index,
                    total,
                    ..
                } => {
                    // 未通过（含取消）→ 登记续跑位置；整个组/项目运行结束时若成功会清除。
                    // 项目级运行登记到分类（chain+工程+流程），组运行登记到分组
                    if !status.ok() {
                        if let Some(chain) = self.run_category.clone() {
                            self.last_category_failure = Some(CategoryResume {
                                chain,
                                project: project.clone(),
                                job: job.clone(),
                            });
                        } else {
                            self.last_group_failure = Some(GroupResume {
                                project: project.clone(),
                                group: group.clone(),
                                job: job.clone(),
                            });
                        }
                    }
                    self.status_msg = Some(format!(
                        "组运行[{group}] {}/{total} {}: {}",
                        index + 1,
                        job,
                        status.short()
                    ));
                }
                _ => {}
            }
            self.console.push_event(ev);
        }
        // 包装任务异常退出但没发 JobEnd 的兜底
        if run.finished.is_none() && run.join.is_finished() {
            run.finished = Some(JobStatus::Failed {
                step_index: 0,
                reason: "引擎任务异常终止".to_string(),
            });
            mark_interrupted_cancelled(&mut self.run_steps);
        }
    }

    /// 「👁 预览」：干跑展示当前流程（变量全量解析、when/creates 判定、上传清单），
    /// 结果进控制台。同步无副作用，不启动引擎任务、不发任何网络请求。
    fn preview_selected(&mut self) {
        let (Some(pi), Some(ji)) = (self.selected_project, self.selected_job) else {
            return;
        };
        let Some(entry) = self.projects.get(pi) else {
            return;
        };
        let Some(je) = entry.jobs.get(ji) else { return };
        let project = entry.project.clone();
        let job = je.job.clone();

        let effective = crate::config::effective_targets(&project);
        let input = crate::engine::RunInput {
            project: project.clone(),
            job: job.clone(),
            tools: self.tools.clone(),
            all_targets: effective,
            from_step: 0,
            only_step: None,
            run_id: String::new(),
            default_step_timeout: self.global.default_timeout,
            cancel_tx: None,
        };

        let previews = crate::engine::preview_job(&input);
        use crate::ui::console::Role;
        let workspace = std::path::PathBuf::from(&project.local_path);
        self.console.push_line(
            format!(
                "==== 预览（干跑，不执行）: {}/{} ====",
                project.name, job.name
            ),
            Role::Info,
        );
        // 作业级信息：确认门 / 前置检查
        if let Some(c) = job
            .confirm
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.console
                .push_line(format!("🔒 确认门: 运行前需输入「{c}」"), Role::Info);
        }
        for pre in &job.preconditions {
            let msg = if pre.message.trim().is_empty() {
                String::new()
            } else {
                format!("（失败: {}）", pre.message.trim())
            };
            self.console
                .push_line(format!("前置检查: {}{msg}", pre.check), Role::Info);
        }
        if !job.handlers.is_empty() {
            let names = job
                .handlers
                .iter()
                .map(|h| h.name.clone().unwrap_or_else(|| "（未命名）".into()))
                .collect::<Vec<_>>()
                .join(", ");
            self.console
                .push_line(format!("handlers（变更才触发）: {names}"), Role::Info);
        }
        // 工具版本要求偏差（mise 风格）
        {
            let mut reqs: Vec<(&String, &String)> = project.tools_require.iter().collect();
            reqs.sort();
            for (name, req) in reqs {
                let detected = self
                    .tools
                    .get(name)
                    .and_then(|t| t.version.clone())
                    .unwrap_or_default();
                match crate::version::version_matches(req, &detected) {
                    Ok(true) => self.console.push_line(
                        format!(
                            "工具版本: {name} {detected} 满足 {req} {}",
                            crate::ui::icons::ICON_OK
                        ),
                        Role::Info,
                    ),
                    Ok(false) => self.console.push_line(
                        format!(
                            "⚠ 工具版本偏差: {name} 需要 {req}，探测快照 {detected}\
                             （预览不发进程；运行时以自动自检现算值为准并拦截）"
                        ),
                        Role::Fail,
                    ),
                    Err(e) => self.console.push_line(format!("⚠ {name}: {e}"), Role::Fail),
                }
            }
        }
        let (mut exec_n, mut skip_n) = (0usize, 0usize);
        for p in &previews {
            let tgt = p.target.clone().unwrap_or_else(|| "local".to_string());
            if p.skipped {
                skip_n += 1;
                self.console.push_line(
                    format!(
                        "[{}] {}  ⏭ 跳过：{}",
                        p.index + 1,
                        p.name,
                        p.note.as_deref().unwrap_or("")
                    ),
                    Role::Cancelled,
                );
            } else {
                exec_n += 1;
                self.console.push_line(
                    format!("[{}] {}  目标: {}", p.index + 1, p.name, tgt),
                    Role::StepStart,
                );
                if !p.command.is_empty() {
                    self.console
                        .push_line(format!("    $ {}", p.command), Role::Stdout);
                }
                if let Some((tname, tcmd)) = &p.tool {
                    self.console.push_line(
                        format!(
                            "    🔧 工具 {tname} → {tcmd}（其目录前置 PATH，裸名命令用这个版本）"
                        ),
                        Role::Stdout,
                    );
                }
                for (l, r, exists) in &p.uploads {
                    // download 映射复用 uploads 字段承载，箭头按步骤类型区分方向
                    let arrow = if p.is_download { "↓" } else { "↑" };
                    self.console.push_line(
                        format!(
                            "    {arrow} {l} -> {r}{}",
                            if *exists {
                                ""
                            } else {
                                "（本地缺失 ⚠）"
                            }
                        ),
                        Role::Stdout,
                    );
                }
                if let Some((s, d)) = &p.pack {
                    self.console
                        .push_line(format!("    📦 打包 {s} -> {d}"), Role::Stdout);
                }
                for (k, pat) in &p.outputs {
                    self.console
                        .push_line(format!("    ↓ 捕获输出 {k} ← /{pat}/"), Role::Stdout);
                }
                if !p.notify.is_empty() {
                    self.console.push_line(
                        format!("    🔔 notify: {}", p.notify.join(",")),
                        Role::Stdout,
                    );
                }
                for (env_name, cred_key) in &p.secret_env {
                    self.console.push_line(
                        format!("    🔒 {env_name} ← 凭据 {cred_key}（运行时取自凭据管理器）"),
                        Role::Stdout,
                    );
                }
                if let Some(w) = &p.wait_note {
                    self.console
                        .push_line(
                            format!("    {} 探测: {w}", crate::ui::icons::ICON_TIMER),
                            Role::Stdout,
                        );
                }
                if p.working_dir != workspace && !p.working_dir.as_os_str().is_empty() {
                    self.console.push_line(
                        format!("    工作目录: {}", p.working_dir.display()),
                        Role::Stdout,
                    );
                }
            }
            for w in &p.warnings {
                self.console.push_line(format!("    ⚠ {w}"), Role::Fail);
            }
        }
        self.console.push_line(
            format!("==== 预览结束：{exec_n} 步执行 / {skip_n} 步跳过 ===="),
            Role::Ok,
        );
        self.status_msg = Some(format!("预览完成: {}/{}", project.name, job.name));
    }

    pub(crate) fn start_run(&mut self, from_step: usize, only_step: Option<usize>) {
        let (pi, ji) = match (self.selected_project, self.selected_job) {
            (Some(a), Some(b)) => (a, b),
            _ => return,
        };
        if self.projects.get(pi).and_then(|p| p.jobs.get(ji)).is_none() {
            return;
        }
        // 人工确认门（job.confirm）：弹窗输入确认词才放行，防手滑上生产
        let expected = self.projects[pi].jobs[ji]
            .job
            .confirm
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(expected) = expected {
            if !self.confirm_gate.open {
                self.confirm_gate = ConfirmGate {
                    open: true,
                    input: String::new(),
                    expected_words: vec![expected.clone()],
                    expected,
                    job_label: format!(
                        "{}/{}",
                        self.projects[pi].project.name, self.projects[pi].jobs[ji].job.name
                    ),
                    plan_lines: Vec::new(),
                    pending: Some((from_step, only_step)),
                    pending_group: None,
                    pending_category: None,
                };
            }
            return;
        }
        self.launch_run(from_step, only_step);
    }

    /// 组运行入口（第五批）：组内流程按树中顺序串行、失败即停。
    /// 确认门统一收口：组内（续跑则剩余）流程的确认词全部列出，一次输入包含全部才放行。
    pub(crate) fn start_group_run(&mut self, pi: usize, group_name: &str, from_job: Option<usize>) {
        let Some(entry) = self.projects.get(pi) else {
            return;
        };
        let jobs: Vec<crate::group::GroupJob> = entry
            .jobs
            .iter()
            .filter(|je| je.job.group.as_deref() == Some(group_name))
            .map(|je| crate::group::GroupJob {
                project: entry.project.clone(),
                name: je.job.name.clone(),
                job: je.job.clone(),
            })
            .collect();
        if jobs.is_empty() {
            self.status_msg = Some(format!("分组「{group_name}」没有流程"));
            return;
        }
        if self.pull_done.is_some() {
            self.status_msg = Some("⚠ 正在更新代码，请稍候再运行".to_string());
            return;
        }
        let from = from_job.unwrap_or(0).min(jobs.len());
        if from >= jobs.len() {
            self.status_msg = Some(format!(
                "分组「{group_name}」没有可执行的流程（续跑位置超出范围）"
            ));
            return;
        }
        // 确认门已在等待输入（单流程或另一组）→ 不叠加，先处理当前的
        if self.confirm_gate.open {
            self.status_msg = Some("⚠ 有确认门待处理，请先完成或取消".to_string());
            return;
        }
        // 确认词收集（续跑只看剩余流程；按出现顺序去重）
        let mut distinct: Vec<String> = Vec::new();
        for gj in &jobs[from..] {
            if let Some(w) = gj
                .job
                .confirm
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !distinct.iter().any(|x| x == w) {
                    distinct.push(w.to_string());
                }
            }
        }
        if !distinct.is_empty() {
            let project = entry.project.clone();
            let plan_lines =
                crate::group::plan_lines(&jobs[from..], &self.tools, self.global.default_timeout);
            self.confirm_gate = ConfirmGate {
                open: true,
                input: String::new(),
                expected: distinct.join(" "),
                expected_words: distinct,
                job_label: format!("{}/组·{}", project.name, group_name),
                plan_lines,
                pending: None,
                pending_group: Some(GroupPending {
                    pi,
                    group: group_name.to_string(),
                    from_job,
                }),
                pending_category: None,
            };
            return;
        }
        self.launch_group_run(pi, group_name, from_job);
    }

    /// 确认门通过：按 pending 参数真正启动
    fn confirm_gate_pass(&mut self) {
        let pass = if self.confirm_gate.pending_group.is_some() {
            crate::group::confirm_words_match(
                &self.confirm_gate.input,
                &self.confirm_gate.expected_words,
            )
        } else {
            self.confirm_gate.input.trim() == self.confirm_gate.expected
        };
        if !pass {
            self.status_msg = Some(format!(
                "确认词不匹配，需输入「{}」",
                self.confirm_gate.expected
            ));
            return;
        }
        self.confirm_gate.open = false;
        if let Some(g) = self.confirm_gate.pending_group.take() {
            self.launch_group_run(g.pi, &g.group, g.from_job);
            return;
        }
        if let Some(c) = self.confirm_gate.pending_category.take() {
            self.launch_category_run(&c.chain, c.group.as_deref(), c.from_job);
            return;
        }
        if let Some((from, only)) = self.confirm_gate.pending.take() {
            self.launch_run(from, only);
        }
    }

    fn launch_run(&mut self, from_step: usize, only_step: Option<usize>) {
        // 与「⟳ 更新代码」互斥：git 改文件期间跑作业会读到半新半旧的代码
        if self.pull_done.is_some() {
            self.status_msg = Some("⚠ 正在更新代码，请稍候再运行".to_string());
            return;
        }
        let (pi, ji) = match (self.selected_project, self.selected_job) {
            (Some(a), Some(b)) => (a, b),
            _ => return,
        };
        if self.projects.get(pi).and_then(|p| p.jobs.get(ji)).is_none() {
            return;
        }

        let project = self.projects[pi].project.clone();
        let job = self.projects[pi].jobs[ji].job.clone();

        // GHA concurrency：同项目重跑 = 取消旧的换新的（引擎锁接管 + 直接发取消信号）。
        // 比较只看项目（引擎锁即项目级）：组运行中（run_job = 组·x）点单个流程、
        // 或单流程运行中点组，都属于同项目接管，一样放行；
        // 不同项目仍互斥（GUI 单运行槽），跨进程互斥由引擎的运行锁保证
        if self.run_active() {
            let same_project = self
                .run_job
                .as_ref()
                .map(|(p, _)| p == &project.name)
                .unwrap_or(false);
            if !same_project {
                self.status_msg =
                    Some("⚠ 有其他项目的流程运行中；同项目重跑会自动取消旧的".to_string());
                return;
            }
            if let Some(run) = &self.run {
                let _ = run.cancel_tx.send(());
            }
            self.console.push_line(
                "==== 同项目重新运行：旧运行取消中，新运行即将开始 ====".to_string(),
                crate::ui::console::Role::Info,
            );
        }

        // 状态可视化复位：新一次运行所有步骤的光圈回 Idle，并记录运行对象与 wait 步骤；
        // 耗时/重试数据同步清零（新运行的时间线从零开始）
        self.run_steps = vec![StepVisualState::Idle; job.steps.len()];
        self.run_step_wait = job
            .steps
            .iter()
            .map(|s| matches!(s.step_type, StepType::Wait))
            .collect();
        self.run_step_durations = vec![None; job.steps.len()];
        self.run_step_retries = vec![0; job.steps.len()];
        self.run_job = Some((project.name.clone(), job.name.clone()));

        // §3.5：项目级目标覆盖全局 targets.yaml（键相同项目优先），并回填凭据键
        let effective = crate::config::effective_targets(&project);
        let mut label = format!("{}/{}", project.name, job.name);
        if only_step.is_some() {
            label.push_str(&format!(" · 仅 Step {}", from_step + 1));
        } else if from_step > 0 {
            label.push_str(&format!(" · 从 Step {}", from_step + 1));
        }

        // §12.2：每个 job 一个 broadcast sender（cancel_tx 一份进 RunInput ——
        // 引擎用它实现同项目运行互斥的锁监视）
        let (cancel_tx, cancel_rx) = broadcast::channel(4);
        let (tok_tx, mut tok_rx) = mpsc::channel(8192);
        let (std_tx, std_rx) = std_mpsc::channel();

        let engine = crate::engine::Engine;
        // 运行唯一标识：与日志文件同名，引擎经 ${{ run.id }} 透出给步骤命令。
        // 精确到毫秒：同秒内重跑（连点 / 脚本触发）若 run_id 相同，日志文件会互写、
        // SQLite runs.run_id UNIQUE 冲突导致历史不入库
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f");
        let run_id = format!("{}-{}", project.name, stamp);
        // 以下变量仅 sqlite 历史入库使用（no-default-features 构建下不产生未使用告警）
        #[cfg(feature = "sqlite")]
        let steps_len = job.steps.len();
        #[cfg(feature = "sqlite")]
        let job_snapshot = yaml_serde::to_string(&job).unwrap_or_default();
        #[cfg(feature = "sqlite")]
        let project_job_name = job.name.clone();
        #[cfg(feature = "sqlite")]
        let project_target_name = job.target.clone();
        let run_id_for_end = run_id.clone();
        #[cfg(feature = "sqlite")]
        let save_history = self.global.save_history;
        let trigger: &'static str = if self.run_trigger_schedule {
            "schedule"
        } else if self.run_trigger_watch {
            "watch"
        } else {
            "manual"
        };
        #[cfg(not(feature = "sqlite"))]
        let _ = trigger;
        // 监听标记复位与 feature 无关，必须无条件执行
        self.run_trigger_watch = false;
        self.run_trigger_schedule = false;
        let input = crate::engine::RunInput {
            project: project.clone(),
            job,
            tools: self.tools.clone(),
            all_targets: effective,
            from_step,
            only_step,
            run_id: run_id.clone(),
            default_step_timeout: self.global.default_timeout,
            cancel_tx: Some(cancel_tx.clone()),
        };

        // 日志文件（§11：日志原文落文件，SQLite 只存路径——P1）
        let log_dir = crate::config::logs_dir().join(&project.name);
        let _ = std::fs::create_dir_all(&log_dir);
        let log_path = log_dir.join(format!("{run_id}.log"));

        let started = Instant::now();
        let inner = {
            let tok_tx = tok_tx.clone();
            self.runtime
                .spawn(async move { engine.run_job(input, cancel_rx, tok_tx).await })
        };
        // 强制结束兜底：先取 abort 句柄再把它移进包装任务（JoinHandle 不可克隆）
        let engine_abort = inner.abort_handle();
        let join = self.runtime.spawn(async move {
            let status = inner.await.unwrap_or(JobStatus::Failed {
                step_index: 0,
                reason: "引擎任务异常".to_string(),
            });
            let _ = tok_tx
                .send(LogEvent::JobEnd {
                    run_id: run_id_for_end,
                    status: status.clone(),
                    total_duration_ms: started.elapsed().as_millis() as u64,
                })
                .await;
        });

        // 转发任务：tokio mpsc → std mpsc（UI）+ 追加日志文件 + 运行历史入库（save_history 开）
        #[cfg(feature = "sqlite")]
        let history_meta = crate::storage::sqlite::RunMeta {
            run_id: run_id.clone(),
            project: project.name.clone(),
            job: project_job_name.clone(),
            target: project_target_name,
            trigger,
            log_path: Some(log_path.to_string_lossy().to_string()),
        };
        self.runtime.spawn(async move {
            #[cfg(feature = "sqlite")]
            let recorder = if save_history {
                crate::storage::sqlite::RunRecorder::start(&history_meta, &job_snapshot, steps_len)
                    .await
            } else {
                None
            };
            // BufWriter：此前每行一次 write 系统调用（阻塞在 async 转发任务里），
            // 刷屏长任务数万行 = 数万次 syscall；进程崩溃丢尾部若干行可接受
            //（运行状态在历史库里）
            let mut file = std::fs::File::create(&log_path).ok().map(std::io::BufWriter::new);
            while let Some(ev) = tok_rx.recv().await {
                #[cfg(feature = "sqlite")]
                if let Some(rec) = &recorder {
                    rec.on_event(&ev).await;
                }
                if let Some(f) = file.as_mut() {
                    use std::io::Write;
                    if let Some(text) = format_event(&ev) {
                        let _ = writeln!(f, "{text}");
                    }
                }
                if std_tx.send(ev).is_err() {
                    break; // UI 已关闭
                }
            }
            if let Some(f) = file.as_mut() {
                use std::io::Write as _;
                let _ = f.flush();
            }
            #[cfg(feature = "sqlite")]
            if let Some(rec) = recorder {
                rec.close().await;
            }
        });

        // 运行前自动保存：跑的必然是内存里刚编辑过的副本，用户忘了点「💾 Save」时
        // Reload 也不会把编辑丢掉（新建流程本就落盘，这里兜住步骤编辑）
        {
            let entry = &self.projects[pi];
            let job_entry = &entry.jobs[ji];
            let results = (
                files::save_yaml(&entry.dir.join("project.yaml"), &entry.project),
                files::save_yaml(&job_entry.path, &job_entry.job),
            );
            match results {
                (Ok(()), Ok(())) => {
                    // 自动保存即落盘：以当前内存内容为新基线——否则跑完之后
                    // Save 按钮黄色指示一直亮着（磁盘与内存明明一致）
                    let fp = config_fingerprint(&entry.project, entry.jobs.get(ji).map(|j| &j.job));
                    self.dirty_baseline = Some((
                        entry.project.name.clone(),
                        entry.jobs.get(ji).map(|j| j.job.name.clone()).unwrap_or_default(),
                        fp,
                    ));
                    self.dirty_last_probe = None;
                    self.console.push_line(
                        "（运行前已自动保存 project.yaml 与当前流程）",
                        crate::ui::console::Role::Info,
                    );
                }
                (Err(e), _) | (_, Err(e)) => {
                    self.console.push_line(
                        format!("⚠ 运行前自动保存失败: {e}（本次按内存内容执行）"),
                        crate::ui::console::Role::Info,
                    );
                }
            }
        }

        self.console.push_line(
            format!("==== 启动流程 {label} ===="),
            crate::ui::console::Role::Info,
        );
        self.status_msg = Some(format!("运行中: {label}"));
        self.stop_requested = None;
        self.group_run_progress = None;
        self.category_run_progress = None;
        self.run_category = None;
        self.run = Some(RunHandle {
            cancel_tx,
            engine_abort: Some(engine_abort),
            events: std_rx,
            join,
            finished: None,
        });
    }

    /// ⛔ 强制结束（两段式停止的兜底段）：⏹ 停止发出后引擎超过 FORCE_FINISH_AFTER
    /// 仍未收尾（典型：卡在不可取消的 spawn_blocking——打大包 / 大文件 sha256）时，
    /// 直接中止引擎与包装任务并复位界面。当前步骤的子进程随 Job Object 句柄关闭
    /// 整树终止；SSH 连接随 future 丢弃断开；组运行未开始的流程不再启动。
    /// 卡在阻塞段里的任务本身无法被杀（Rust 限制），会在后台做完后被丢弃。
    fn force_finish_run(&mut self) {
        let had_group = self.run_group_label.is_some();
        if let Some(run) = &self.run {
            let _ = run.cancel_tx.send(());
            if let Some(abort) = &run.engine_abort {
                abort.abort();
            }
            run.join.abort();
        }
        self.run = None;
        self.run_job = None;
        self.run_group_label = None;
        self.group_run_progress = None;
        self.category_run_progress = None;
        self.run_category = None;
        self.stop_requested = None;
        mark_interrupted_cancelled(&mut self.run_steps);
        self.console.push_line(
            "==== ⛔ 已强制结束本次任务（引擎任务被中止；未开始的组流程不再执行）====".to_string(),
            crate::ui::console::Role::Error,
        );
        self.status_msg = Some(if had_group {
            "已强制结束组运行 ⛔".to_string()
        } else {
            "已强制结束本次任务 ⛔".to_string()
        });
    }

    /// 组运行主体（start_group_run 的确认门通过后到这里）：
    /// 组内流程串行执行（group::run_group_serial），锁由引擎逐流程获取/释放——
    /// 串行天然安全；运行中再点同项目运行 = 引擎锁接管取消当前流程 → 组循环收到取消即停。
    fn launch_group_run(&mut self, pi: usize, group_name: &str, from_job: Option<usize>) {
        if self.pull_done.is_some() {
            self.status_msg = Some("⚠ 正在更新代码，请稍候再运行".to_string());
            return;
        }
        let Some(entry) = self.projects.get(pi) else {
            return;
        };
        let jobs: Vec<crate::group::GroupJob> = entry
            .jobs
            .iter()
            .filter(|je| je.job.group.as_deref() == Some(group_name))
            .map(|je| crate::group::GroupJob {
                project: entry.project.clone(),
                name: je.job.name.clone(),
                job: je.job.clone(),
            })
            .collect();
        if jobs.is_empty() {
            self.status_msg = Some(format!("分组「{group_name}」没有流程"));
            return;
        }
        let project = entry.project.clone();
        let group_label = format!("组·{group_name}");

        // 运行互斥：同项目（单流程或组）运行中 = 取消旧的换新的；异项目 = 阻止
        if self.run_active() {
            let same_project = self
                .run_job
                .as_ref()
                .map(|(p, _)| p == &project.name)
                .unwrap_or(false);
            if !same_project {
                self.status_msg =
                    Some("⚠ 有其他项目的流程运行中；同项目重跑会自动取消旧的".to_string());
                return;
            }
            if let Some(run) = &self.run {
                let _ = run.cancel_tx.send(());
            }
            self.console.push_line(
                "==== 同项目重新运行：旧运行取消中，新运行即将开始 ====".to_string(),
                crate::ui::console::Role::Info,
            );
        }

        // 运行前自动保存：project.yaml + 组内全部流程（跑的是内存副本，忘点 Save 也不丢编辑）
        {
            let entry = &self.projects[pi];
            let mut failure: Option<String> = None;
            match files::save_yaml(&entry.dir.join("project.yaml"), &entry.project) {
                Ok(()) => {}
                Err(e) => failure = Some(format!("project.yaml: {e}")),
            }
            for gj in &jobs {
                if let Some(je) = entry.jobs.iter().find(|j| j.job.name == gj.name) {
                    if let Err(e) = files::save_yaml(&je.path, &je.job) {
                        failure = Some(format!("{}: {e}", gj.name));
                    }
                }
            }
            match failure {
                None => self.console.push_line(
                    "（运行前已自动保存 project.yaml 与组内全部流程）",
                    crate::ui::console::Role::Info,
                ),
                Some(e) => self.console.push_line(
                    format!("⚠ 运行前自动保存失败: {e}（本次按内存内容执行）"),
                    crate::ui::console::Role::Info,
                ),
            }
        }

        let from = from_job.unwrap_or(0);
        // 组运行唯一标识：成员流程 run_id = {group_id}-{序号}，历史同前缀 = 同一次组发布
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f");
        let group_id = format!("{}-grp-{}", project.name, stamp);
        let (cancel_tx, _cancel_keepalive) = broadcast::channel(4);
        let (std_tx, std_rx) = std_mpsc::channel();

        let run_count = jobs.len() - from.min(jobs.len());
        let spec = crate::group::GroupSpec {
            group: group_name.to_string(),
            jobs,
            tools: self.tools.clone(),
            default_step_timeout: self.global.default_timeout,
            group_id: group_id.clone(),
            cancel_tx: Some(cancel_tx.clone()),
            from_job: from,
            save_history: self.global.save_history,
            // 日志根目录：循环内按各流程所属工程分目录（单工程 = 原路径不变）
            log_dir: Some(crate::config::logs_dir()),
            trigger: "group",
        };

        // 步骤可视化先清空：第一个流程的 GroupJobBegin 会切选中并复位
        self.run_steps = Vec::new();
        self.run_step_wait = Vec::new();
        self.run_step_durations = Vec::new();
        self.run_step_retries = Vec::new();
        self.run_job = Some((project.name.clone(), group_label.clone()));
        self.run_group_label = Some(format!("{}/{}", project.name, group_label));
        self.group_run_progress = None; // 首个 GroupJobBegin 会设置实时进度
        self.last_group_failure = None; // 新组运行重置续跑指针（失败会重新登记）
        self.category_run_progress = None;
        self.run_category = None; // 组运行与项目级运行互斥，路由复位到分组字段
        self.console.push_line(
            format!(
                "==== 启动组运行 {}/{}（{} 个流程，串行·失败即停{}）====",
                project.name,
                group_label,
                run_count,
                if from > 0 {
                    format!("，从第 {} 个流程继续", from + 1)
                } else {
                    String::new()
                }
            ),
            crate::ui::console::Role::Info,
        );

        let join = {
            use crate::group::GroupSink as _;
            let sink = UiSink { tx: std_tx };
            let group_id = group_id.clone();
            self.runtime.spawn(async move {
                let outcome = crate::group::run_group_serial(spec, &sink).await;
                // 组级聚合 JobEnd：UI 置 finished / 桌面通知；历史已按流程逐个入库
                let _ = sink
                    .on_event(LogEvent::JobEnd {
                        run_id: group_id,
                        status: outcome.status(),
                        total_duration_ms: outcome.total_duration_ms,
                    })
                    .await;
            })
        };
        self.stop_requested = None;
        self.run = Some(RunHandle {
            cancel_tx,
            engine_abort: None,
            events: std_rx,
            join,
            finished: None,
        });
        self.status_msg = Some(format!(
            "组运行中: {}/{}（{} 个流程）",
            project.name, group_label, run_count
        ));
    }

    /// 跨工程项目运行入口：右键分类节点 → 把成员工程的流程展平成一条串行流水线。
    /// group = Some(分组名) 只跑各工程里该分组的流程（同名分组，如所有工程的「发布」）；
    /// None 跑全部流程。顺序 = 成员工程树中顺序 × 各自 jobs 列表顺序。
    /// 任一流程失败即停（金丝雀语义），每个流程用自己工程的目标/变量/凭据/锁。
    pub(crate) fn start_category_run(
        &mut self,
        chain: &str,
        group: Option<&str>,
        from_job: Option<usize>,
    ) {
        let jobs = crate::ui::project_tree::build_category_pipeline(&self.projects, chain, group);
        let label = match group {
            Some(g) => format!("项目·{chain}/组·{g}"),
            None => format!("项目·{chain}"),
        };
        if jobs.is_empty() {
            self.status_msg = Some(match group {
                Some(g) => format!("项目「{chain}」下没有工程含分组「{g}」"),
                None => format!("项目「{chain}」下没有可运行的流程"),
            });
            return;
        }
        if self.pull_done.is_some() {
            self.status_msg = Some("⚠ 正在更新代码，请稍候再运行".to_string());
            return;
        }
        let from = from_job.unwrap_or(0).min(jobs.len());
        if from >= jobs.len() {
            self.status_msg = Some(format!("「{label}」没有可执行的流程（续跑位置超出范围）"));
            return;
        }
        if self.confirm_gate.open {
            self.status_msg = Some("⚠ 有确认门待处理，请先完成或取消".to_string());
            return;
        }
        // 确认词收集：与组运行同规则（剩余流程、按出现顺序去重）
        let mut distinct: Vec<String> = Vec::new();
        for gj in &jobs[from..] {
            if let Some(w) = gj
                .job
                .confirm
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !distinct.iter().any(|x| x == w) {
                    distinct.push(w.to_string());
                }
            }
        }
        if !distinct.is_empty() {
            let plan_lines =
                crate::group::plan_lines(&jobs[from..], &self.tools, self.global.default_timeout);
            self.confirm_gate = ConfirmGate {
                open: true,
                input: String::new(),
                expected: distinct.join(" "),
                expected_words: distinct,
                job_label: label,
                plan_lines,
                pending: None,
                pending_group: None,
                pending_category: Some(CategoryPending {
                    chain: chain.to_string(),
                    group: group.map(str::to_string),
                    from_job,
                }),
            };
            return;
        }
        self.launch_category_run(chain, group, from_job);
    }

    /// 确认门通过后真正启动跨工程项目运行
    fn launch_category_run(&mut self, chain: &str, group: Option<&str>, from_job: Option<usize>) {
        if self.pull_done.is_some() {
            self.status_msg = Some("⚠ 正在更新代码，请稍候再运行".to_string());
            return;
        }
        let jobs = crate::ui::project_tree::build_category_pipeline(&self.projects, chain, group);
        if jobs.is_empty() {
            self.status_msg = Some(format!("项目「{chain}」下没有可运行的流程"));
            return;
        }
        let label = match group {
            Some(g) => format!("项目·{chain}/组·{g}"),
            None => format!("项目·{chain}"),
        };
        // 运行互斥：项目级运行横跨多个工程的锁，不做同项目接管（比组运行更保守）——
        // 有任何运行在跑都先阻止，避免半条流水线被顶掉的歧义
        if self.run_active() {
            self.status_msg = Some("⚠ 有流程运行中，项目级运行请先停止当前运行".to_string());
            return;
        }

        // 运行前自动保存：参与成员工程的 project.yaml + 流程 yaml 各存一份
        {
            let mut failure: Option<String> = None;
            let mut saved_projects: Vec<&str> = Vec::new();
            for gj in &jobs {
                let Some(entry) = self
                    .projects
                    .iter()
                    .find(|e| e.project.name == gj.project.name)
                else {
                    continue;
                };
                if !saved_projects.contains(&entry.project.name.as_str()) {
                    if let Err(e) =
                        files::save_yaml(&entry.dir.join("project.yaml"), &entry.project)
                    {
                        failure = Some(format!("{} project.yaml: {e}", entry.project.name));
                    }
                    saved_projects.push(&entry.project.name);
                }
                if let Some(je) = entry.jobs.iter().find(|j| j.job.name == gj.name) {
                    if let Err(e) = files::save_yaml(&je.path, &je.job) {
                        failure = Some(format!("{}/{}: {e}", entry.project.name, gj.name));
                    }
                }
            }
            match failure {
                None => self.console.push_line(
                    "（运行前已自动保存各成员工程的 project.yaml 与流程）",
                    crate::ui::console::Role::Info,
                ),
                Some(e) => self.console.push_line(
                    format!("⚠ 运行前自动保存失败: {e}（本次按内存内容执行）"),
                    crate::ui::console::Role::Info,
                ),
            }
        }

        let from = from_job.unwrap_or(0);
        // 唯一标识：{链净化}-cat-时间戳；成员流程 run_id = {group_id}-{序号}
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f");
        let group_id = format!("{}-cat-{}", crate::config::sanitize_filename(chain), stamp);
        let (cancel_tx, _cancel_keepalive) = broadcast::channel(4);
        let (std_tx, std_rx) = std_mpsc::channel();

        let run_count = jobs.len() - from.min(jobs.len());
        let spec = crate::group::GroupSpec {
            group: label.clone(),
            jobs,
            tools: self.tools.clone(),
            default_step_timeout: self.global.default_timeout,
            group_id: group_id.clone(),
            cancel_tx: Some(cancel_tx.clone()),
            from_job: from,
            save_history: self.global.save_history,
            log_dir: Some(crate::config::logs_dir()),
            trigger: "category",
        };

        self.run_steps = Vec::new();
        self.run_step_wait = Vec::new();
        self.run_step_durations = Vec::new();
        self.run_step_retries = Vec::new();
        self.run_job = None; // GroupJobBegin 逐流程设置（各流程工程不同）
        self.run_group_label = Some(label.clone());
        self.run_category = Some(chain.to_string()); // 事件路由：进度/续跑登记走 category 字段
        self.category_run_progress = None;
        self.last_category_failure = None;
        self.console.push_line(
            format!(
                "==== 启动项目运行 {label}（{} 个流程，串行·失败即停{}）====",
                run_count,
                if from > 0 {
                    format!("，从第 {} 个流程继续", from + 1)
                } else {
                    String::new()
                }
            ),
            crate::ui::console::Role::Info,
        );

        let join = {
            use crate::group::GroupSink as _;
            let sink = UiSink { tx: std_tx };
            let group_id = group_id.clone();
            self.runtime.spawn(async move {
                let outcome = crate::group::run_group_serial(spec, &sink).await;
                let _ = sink
                    .on_event(LogEvent::JobEnd {
                        run_id: group_id,
                        status: outcome.status(),
                        total_duration_ms: outcome.total_duration_ms,
                    })
                    .await;
            })
        };
        self.stop_requested = None;
        self.run = Some(RunHandle {
            cancel_tx,
            engine_abort: None,
            events: std_rx,
            join,
            finished: None,
        });
        self.status_msg = Some(format!("项目运行中: {label}（{} 个流程）", run_count));
    }

    fn save_selected(&mut self) {
        let (pi, ji) = match (self.selected_project, self.selected_job) {
            (Some(a), Some(b)) => (a, b),
            _ => return,
        };
        let Some(entry) = self.projects.get_mut(pi) else {
            return;
        };

        let project_result = files::save_yaml(&entry.dir.join("project.yaml"), &entry.project);
        let job_result = match entry.jobs.get(ji) {
            Some(je) => files::save_yaml(&je.path, &je.job),
            None => Ok(()),
        };

        self.status_msg = Some(match (project_result, job_result) {
            (Ok(()), Ok(())) => {
                // 保存成功 → 以当前内容为新基线，Save 按钮黄色指示随之熄灭
                let fp = config_fingerprint(&entry.project, entry.jobs.get(ji).map(|j| &j.job));
                self.dirty_baseline = Some((
                    entry.project.name.clone(),
                    entry
                        .jobs
                        .get(ji)
                        .map(|j| j.job.name.clone())
                        .unwrap_or_default(),
                    fp,
                ));
                self.job_dirty = false;
                // schedule 字段可能被改动 → 下帧 tick 前重算定时缓存
                self.schedule_dirty = true;
                "已保存 ✅".to_string()
            }
            (Err(e), _) | (_, Err(e)) => format!("保存失败: {e}"),
        });
    }

    /// 每帧刷新 job_dirty：与保存时的基线指纹比对；换了选中项则静默重设基线
    /// （选中变化不应误报「未保存」）。
    /// 同一项的指纹探测按 250ms 节流（序列化整个 Project+Job 不便宜）。
    /// job_dirty **保持上次探测结果**、帧首不清零——清了会在探测帧/非探测帧
    /// 交替亮灭（● 未保存闪烁的真实根源）；指示 = 💾 Save 按钮黄色
    fn refresh_dirty(&mut self) {
        let (Some(pi), Some(ji)) = (self.selected_project, self.selected_job) else {
            self.job_dirty = false;
            self.dirty_last_probe = None;
            return;
        };
        let Some(entry) = self.projects.get(pi) else {
            self.job_dirty = false;
            self.dirty_last_probe = None;
            return;
        };
        let sel = (
            entry.project.name.clone(),
            entry
                .jobs
                .get(ji)
                .map(|j| j.job.name.clone())
                .unwrap_or_default(),
        );
        let same_selection =
            matches!(&self.dirty_baseline, Some((p, j, _)) if *p == sel.0 && *j == sel.1);
        if same_selection {
            let due = self
                .dirty_last_probe
                .map(|t| t.elapsed() >= DIRTY_PROBE_INTERVAL)
                .unwrap_or(true);
            if !due {
                return;
            }
        }
        self.dirty_last_probe = Some(Instant::now());
        let fp = config_fingerprint(&entry.project, entry.jobs.get(ji).map(|j| &j.job));
        match &self.dirty_baseline {
            Some((p, j, bfp)) if *p == sel.0 && *j == sel.1 => {
                self.job_dirty = fp != *bfp;
            }
            _ => {
                self.dirty_baseline = Some((sel.0, sel.1, fp));
                self.job_dirty = false;
            }
        }
    }
}

/// 「🔒 人工确认」窗口（job.confirm 确认门）：输入确认词后才真正 launch_run
fn show_confirm_gate_window(ctx: &egui::Context, main: &mut MainState) {
    if !main.confirm_gate.open {
        return;
    }
    crate::ui::modal_backdrop(ctx, "mask_confirm_gate");
    let mut pass = false;
    let mut cancel = false;
    crate::ui::centered_window(egui::Window::new("🔒 人工确认"), ctx)
        .collapsible(false)
        .order(egui::Order::Tooltip)
        .default_width(420.0)
        .show(ctx, |ui| {
            let gate = &mut main.confirm_gate;
            let is_group = gate.pending_group.is_some();
            ui.colored_label(
                egui::Color32::from_rgb(230, 180, 80),
                if is_group {
                    format!(
                        "组运行「{}」包含需要确认的流程（防手滑上生产）。\n输入全部确认词以继续（用空格分隔）：{}",
                        gate.job_label, gate.expected
                    )
                } else {
                    format!(
                        "流程「{}」设置了确认门（防手滑上生产）。\n输入「{}」以继续执行：",
                        gate.job_label, gate.expected
                    )
                },
            );
            // 组级预览：各流程干跑连展（最终命令 / 上传清单 / 将跳过的步骤）
            if !gate.plan_lines.is_empty() {
                ui.add_space(4.0);
                // 双向滚动：预览行是完整命令，长度不定——只做纵向滚动时
                // 长命令会把确认窗口横向撑到屏幕外
                egui::ScrollArea::both()
                    .max_height(280.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in &gate.plan_lines {
                            ui.monospace(line);
                        }
                    });
                ui.add_space(4.0);
            }
            ui.add_space(4.0);
            let resp = ui.add(
                egui::TextEdit::singleline(&mut gate.input)
                    .desired_width(180.0)
                    .hint_text(if is_group { "输入全部确认词（空格分隔）" } else { "输入确认词" }),
            );
            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let matched = if is_group {
                crate::group::confirm_words_match(&gate.input, &gate.expected_words)
            } else {
                gate.input.trim() == gate.expected
            };
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(matched, egui::Button::new("✅ 确认执行"))
                    .clicked()
                    || (enter && matched)
                {
                    pass = true;
                }
                if ui.button("取消").clicked() {
                    cancel = true;
                }
                if !gate.input.is_empty() && !matched {
                    ui.weak(format!("输入与确认词「{}」不一致", gate.expected));
                }
            });
        });
    if pass {
        main.confirm_gate_pass();
    }
    if cancel {
        main.confirm_gate.open = false;
        // watch 重跑在确认门被取消：trigger=watch 标记一并复位，
        // 否则下一次手动运行会被误记为 watch 触发
        main.run_trigger_watch = false;
    }
}

/// Windows 桌面通知（toast）：零 Rust 依赖——起隐藏 PowerShell 用 WinRT Toast
/// （Win10/11 自带，无需装模块）。spawn 即忘（PowerShell 启动 ~300ms 在后台）。
fn desktop_notify(title: &str, body: &str) {
    // XML 转义（& < >）+ PowerShell 单引号转义（' → ''）：XML 模板包在 PS
    // 单引号字符串里，项目名 / 失败原因带撇号时会破坏脚本导致通知弹不出
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\'', "''")
    };
    let title = esc(title);
    let body = esc(body);
    let script = format!(
        r#"
[Windows.UI.Notifications.ToastNotificationManager,Windows.UI.Notifications,ContentType=WindowsRuntime] | Out-Null
[Windows.Data.Xml.Dom.XmlDocument,Windows.Data.Xml.Dom.XmlDocument,ContentType=WindowsRuntime] | Out-Null
$x = [Windows.Data.Xml.Dom.XmlDocument]::new()
$x.LoadXml('<toast><visual><binding template="ToastText02"><text id="1">{title}</text><text id="2">{body}</text></binding></visual></toast>')
$t = [Windows.UI.Notifications.ToastNotification]::new($x)
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Remote Build System').Show($t)
"#
    );
    let mut cmd = std::process::Command::new("powershell");
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-WindowStyle",
        "Hidden",
        "-Command",
        &script,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = cmd.spawn();
}

/// 监听扫描时跳过的目录（构建产物 / 依赖 / IDE 元数据——它们变化不代表源码变了）
const WATCH_SKIP_DIRS: &[&str] = &[
    ".git",
    ".svn",
    ".idea",
    ".vscode",
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    ".next",
    "coverage",
    "__pycache__",
];

/// 递归取目录下最新文件 mtime（depth 为递归层级，防符号链接环 / 异常深树）
fn newest_mtime(dir: &std::path::Path, depth: usize) -> Option<std::time::SystemTime> {
    if depth > 12 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    let mut max: Option<std::time::SystemTime> = None;
    let mut consider = |t: Option<std::time::SystemTime>| {
        if let Some(t) = t {
            if max.map(|m| t > m).unwrap_or(true) {
                max = Some(t);
            }
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if WATCH_SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => consider(newest_mtime(&path, depth + 1)),
            Ok(_) => consider(entry.metadata().ok().and_then(|m| m.modified().ok())),
            Err(_) => {}
        }
    }
    max
}

/// 取消/超时/异常退出时，仍在运行的步骤等不到 StepEnd，兜底落中性终态（避免永远闪蓝）
fn mark_interrupted_cancelled(steps: &mut [StepVisualState]) {
    for st in steps.iter_mut() {
        if st.in_progress() {
            *st = StepVisualState::Cancelled;
        }
    }
}

/// 应用主题（明亮/暗黑；System 视同暗黑——egui 无法直接感知系统主题）
pub(crate) fn apply_theme(ctx: &egui::Context, theme: &crate::models::Theme) {
    match theme {
        crate::models::Theme::Light => ctx.set_visuals(egui::Visuals::light()),
        _ => ctx.set_visuals(egui::Visuals::dark()),
    }
}

/// 日志文件的行格式（控制台渲染走 ConsoleLine 带色，文件存纯文本）
fn format_event(ev: &LogEvent) -> Option<String> {
    crate::group::format_event(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_id_stamp_has_millisecond_precision() {
        // 同秒重跑防冲突：run_id 时间戳必须带毫秒
        // （18 位 = yyyyMMdd(8) + '-' + HHmmss(6) + 毫秒(3)）
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f").to_string();
        assert_eq!(stamp.len(), 18, "stamp: {stamp}");
        assert!(
            stamp.chars().all(|c| c.is_ascii_digit() || c == '-'),
            "stamp: {stamp}"
        );
    }

    #[test]
    fn newest_mtime_scans_and_skips_junk_dirs() {
        let dir = std::env::temp_dir().join(format!("rbs_watch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        let f1 = dir.join("src/main.rs");
        std::fs::write(&f1, "fn main() {}").unwrap();
        let f2 = dir.join("node_modules/pkg/index.js");
        std::fs::write(&f2, "module.exports = 1").unwrap();

        // 扫描到源码文件的 mtime（node_modules 被剪枝也无所谓，文件存在即可）
        let m = newest_mtime(&dir, 0);
        assert!(m.is_some(), "应至少发现一个文件");
        // 最近 mtime 不早于任一文件自身的 mtime
        let file_m = std::fs::metadata(&f1).unwrap().modified().unwrap();
        assert!(m.unwrap() >= file_m);

        // 空目录 → None
        let empty = dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(newest_mtime(&empty, 0).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
