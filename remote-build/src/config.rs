//! 配置管理（设计文档 §3.6 / §7 / §10.1）。
//!
//! 目录布局：
//! ~/.remote-build/
//! ├── config.yaml      全局设置
//! ├── tools.yaml       工具链（首次探测生成）
//! ├── targets.yaml     SSH / k8s 目标
//! ├── projects/        构建配置仓库（用户 git clone 到这里）
//! └── logs/            运行日志

use crate::env_detect::DetectionReport;
use crate::models::*;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 应用根目录；测试可通过 REMOTE_BUILD_HOME 环境变量重定向
pub fn app_root() -> PathBuf {
    if let Ok(p) = std::env::var("REMOTE_BUILD_HOME") {
        return PathBuf::from(p);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".remote-build")
}

pub fn config_path() -> PathBuf {
    app_root().join("config.yaml")
}
pub fn tools_path() -> PathBuf {
    app_root().join("tools.yaml")
}
pub fn projects_dir() -> PathBuf {
    app_root().join("projects")
}
pub fn logs_dir() -> PathBuf {
    app_root().join("logs")
}

/// 代码工作区根：~/.remote-build/workspace（git 克隆的默认落点）。
/// 与 projects/（配置目录）彻底分离——仓库自带的 project.yaml / *.yaml
/// 不会与配置同名冲突，也不会被流程发现逻辑误当流程解析
pub fn workspace_dir() -> PathBuf {
    app_root().join("workspace")
}

/// git 克隆的默认目标目录：workspace/<项目名>
pub fn default_clone_target(name: &str) -> PathBuf {
    workspace_dir().join(name)
}

/// 跨机器路径自适应：配置是纯 YAML 文件，拷给别人（或换机器）时 local_path
/// 里的用户目录还是创建机器的（如 C:\Users\张三\.remote-build\workspace\demo），
/// 本机不存在就会报「目录不存在」。这里把它重映射到本机 workspace_dir()，
/// 顺手展开 `~/` 前缀；路径本机就有效（或不含 workspace 标记）则原样返回。
pub fn remap_local_path(local_path: &str) -> String {
    let s = local_path.trim();
    if s.is_empty() {
        return local_path.to_string();
    }
    // `~/…` 可移植写法 → 展开为当前用户主目录
    if let Some(rest) = s.strip_prefix('~') {
        if rest.is_empty() || rest.starts_with(['/', '\\']) {
            let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
            return home
                .join(rest.trim_start_matches(['/', '\\']))
                .to_string_lossy()
                .into_owned();
        }
    }
    // 本机已存在的路径不动（原机器上幂等；REMOTE_BUILD_HOME 重定向等自定义布局零影响）
    if Path::new(s).exists() {
        return local_path.to_string();
    }
    // 指向「任意用户/.remote-build/workspace」的旧绝对路径 → 换成当前机器的工作区
    const MARK: &str = "/.remote-build/workspace";
    let norm = s.replace('\\', "/");
    if let Some(pos) = norm.to_ascii_lowercase().find(MARK) {
        let tail = norm[pos + MARK.len()..].trim_start_matches('/');
        let remapped = if tail.is_empty() {
            workspace_dir()
        } else {
            workspace_dir().join(tail.replace('/', std::path::MAIN_SEPARATOR_STR))
        };
        return remapped.to_string_lossy().into_owned();
    }
    local_path.to_string()
}

/// 创建目录骨架（§7.1 首次启动第一步）
pub fn ensure_layout() -> std::io::Result<()> {
    std::fs::create_dir_all(projects_dir())?;
    std::fs::create_dir_all(logs_dir())?;
    std::fs::create_dir_all(workspace_dir())?;
    Ok(())
}

pub fn is_first_run() -> bool {
    !config_path().exists()
}

pub fn default_global() -> GlobalConfig {
    let mut g = GlobalConfig::default();
    g.projects_root = projects_dir().to_string_lossy().to_string();
    g
}

// ---------------------------------------------------------------------------
// 读写
// ---------------------------------------------------------------------------

pub fn load_global() -> Result<GlobalConfig> {
    let p = config_path();
    if !p.exists() {
        return Ok(default_global());
    }
    crate::storage::files::load_yaml(&p)
}

pub fn save_global(cfg: &GlobalConfig) -> Result<()> {
    let res = crate::storage::files::save_yaml(&config_path(), cfg);
    // putty.custom_path 可能变了，传输层的探测缓存需要失效重探
    crate::transport::putty::invalidate_detection_cache();
    res
}

pub fn load_tools() -> Result<ToolsFile> {
    let p = tools_path();
    if !p.exists() {
        return Ok(ToolsFile::default());
    }
    crate::storage::files::load_yaml(&p)
}

pub fn save_tools(tools: &ToolsFile) -> Result<()> {
    crate::storage::files::save_yaml(&tools_path(), tools)
}

// ---------------------------------------------------------------------------
// 首次启动生成（§7.1 / §17.3）
// ---------------------------------------------------------------------------

/// 根据探测结果生成 tools.yaml / config.yaml / 示例项目
/// （v0.4 调整：目标随项目走，不再生成全局 targets.yaml）
pub fn first_run_generate(report: &DetectionReport) -> Result<()> {
    ensure_layout().context("创建目录结构失败")?;
    merge_detection(report)?;
    // config.yaml
    if !config_path().exists() {
        save_global(&default_global())?;
    }

    // 示范项目：五本合集演示各类步骤用法
    create_example_project()?;
    Ok(())
}

/// 把探测结果合并进 tools.yaml 并落盘（首启生成 / 目标管理的「重新探测」共用）：
/// 同名条目更新 command/version/来源（保留用户配的 env、类型）；新探测到的插入；
/// 用户手动添加的自定义工具不受影响。返回写入的工具数。
pub fn merge_detection(report: &DetectionReport) -> Result<usize> {
    let mut file = load_tools().unwrap_or_default();
    let mut count = 0usize;
    for dt in &report.tools {
        if !dt.ok {
            continue;
        }
        let entry = file.tools.entry(dt.name.clone()).or_insert_with(|| Tool {
            name: dt.name.clone(),
            tool_type: ToolType::System,
            command: String::new(),
            version: None,
            version_check: None,
            detected_from: None,
            env: BTreeMap::new(),
        });
        entry.command = dt.command.clone();
        entry.version = dt.version.clone();
        entry.version_check = dt.version_check.clone();
        entry.detected_from = Some(dt.source.clone());
        count += 1;
    }
    if report.putty.found {
        let entry = file
            .tools
            .entry("putty".to_string())
            .or_insert_with(|| Tool {
                name: "putty".to_string(),
                tool_type: ToolType::Custom,
                command: String::new(),
                version: None,
                version_check: None,
                detected_from: None,
                env: BTreeMap::new(),
            });
        entry.command = report.putty.pscp.to_string_lossy().to_string();
        entry.version = report.putty.version.clone();
        // 套件版本验证 = plink -V（putty.exe 是 GUI 程序打不了 stdout；
        // plink 完整路径经 command 所在目录解析，安装器默认不进 PATH 也能验）
        entry.version_check = Some("plink -V".to_string());
        entry.detected_from = Some(report.putty.source.clone());
        count += 1;
    } else {
        // 探测不到 putty 时清掉**自动探测**留下的旧条目（内置捆绑目录时代的
        // 残留就属于此类），否则目标面板的工具清单会一直刷出已不存在的 putty。
        // 手动添加（detected_from = None / "preset" / 用户改写）的条目保留。
        const AUTO_SOURCES: [&str; 4] = ["custom", "builtin", "PATH", "Program Files"];
        if file
            .tools
            .get("putty")
            .and_then(|t| t.detected_from.as_deref())
            .is_some_and(|src| AUTO_SOURCES.contains(&src))
        {
            file.tools.remove("putty");
        }
    }
    save_tools(&file)?;
    Ok(count)
}

pub fn local_target() -> Target {
    Target {
        name: "local".to_string(),
        target_type: TargetType::Local,
        transport: None,
        work_root: None,
        env: BTreeMap::new(),
        cred_key: None,
    }
}

/// 项目级目标的规范化（§3.5）：回填 Target.name = 键名、凭据键 = {项目}/{目标}——
/// 不同项目的同名目标（如各自的 prod）密码互不干扰（§14）。
/// v0.4 调整：目标仅定义在 project.yaml，不再有全局 targets.yaml。
pub fn effective_targets(project: &Project) -> BTreeMap<String, Target> {
    let mut out = BTreeMap::new();
    for (k, t) in &project.targets {
        let mut t = t.clone();
        t.name = k.clone();
        t.cred_key = Some(format!("{}/{k}", project.name));
        out.insert(k.clone(), t);
    }
    out
}

/// 本地目标的单条映射（项目 targets 初始化用）
pub fn local_targets_map() -> YamlMap<Target> {
    [local_target()]
        .into_iter()
        .map(|t| (t.name.clone(), t))
        .collect()
}

/// 净化链 → category 字段值（None/空链 = None 平铺）。落盘字段与目录逐段一致，
/// 新建（create_project_entry_in）与归类搬移（relocate_project_dir）共用
pub fn category_field(category: Option<&str>) -> Option<String> {
    let chain = sanitize_category_chain(category);
    (!chain.is_empty()).then(|| chain.join("/"))
}

/// 工程配置目录：projects/<归类链逐段净化>/<工程名>；None/空 = 平铺在根。
/// 新建（create_project_entry_in）、归类搬移（relocate_project_dir）、
/// 改名（rename_project）三处共用——同一个 (归类, 名字) 在所有路径下算出的
/// 目录必须一致，否则字段与实际位置脱钩（树显示与磁盘对不上）。
pub fn project_config_dir(root: &Path, category: Option<&str>, name: &str) -> PathBuf {
    // 每段目录名单独净化（整串净化会把 "/" 一起换掉；工程名上层已 sanitize_name）
    let mut dir = root.to_path_buf();
    for seg in sanitize_category_chain(category) {
        dir = dir.join(seg);
    }
    dir.join(name)
}

/// 生成 project.yaml + 起始 build.yaml（Git clone 完成后 / 本地目录模式创建时调用）。
/// 返回项目配置目录；category（"/" 分隔的层级路径，深度不限）决定目录为
/// projects/<a>/<b>/<工程>/，净化后的链原样写入 category 字段；None/空 = 平铺。
///
/// 同名工程已有配置（换 git 地址后重新克隆 / 本地目录重建）时只更新 local_path，
/// 变量组 / 项目目标 / 工具覆盖 / 流程列表全部保留——它们是用户调过的东西，
/// 直接用新默认覆盖会无声清空（真实踩坑：重建后变量组全没了）；起始 build.yaml
/// 同理只在不存在时写入。旧 project.yaml 解析失败则报错退出，不覆盖销毁。
pub fn create_project_entry_in(
    category: Option<&str>,
    name: &str,
    local_path: &Path,
) -> Result<PathBuf> {
    let dir = project_config_dir(&projects_dir(), category, name);
    std::fs::create_dir_all(&dir)?;

    let project_file = dir.join("project.yaml");
    let project = if project_file.exists() {
        let mut existing: Project = crate::storage::files::load_yaml(&project_file)
            .with_context(|| {
                format!(
                    "同名工程已有配置但无法解析: {}——先修复或手动删除后再新建",
                    project_file.display()
                )
            })?;
        existing.local_path = local_path.to_string_lossy().to_string();
        existing
    } else {
        Project {
            name: name.to_string(),
            description: None,
            category: category_field(category),
            local_path: local_path.to_string_lossy().to_string(),
            variables: BTreeMap::new(),
            tools: BTreeMap::new(),
            jobs: vec!["build".to_string()],
            targets: crate::config::local_targets_map(),
            tools_require: BTreeMap::new(),
            groups: Vec::new(),
        }
    };
    crate::storage::files::save_yaml(&project_file, &project)?;

    // git 仓库目录（克隆完成 / 本地选择的现成仓库）→ 起步流程自带
    // 「查看版本 + 拉取最新」两条，每次运行天然用最新代码；纯本地目录 → 单条示例
    let is_git = local_path.join(".git").exists();
    let steps = if is_git {
        git_starter_steps()
    } else {
        starter_steps()
    };
    // git 项目默认带一条 git 可用性前置：环境缺 git 时零秒失败并给一句人话，
    // 而不是跑到拉取步骤才报一条难懂的命令错误（前置检查的本职用法）
    let preconditions = if is_git {
        vec![Precondition {
            check: "git --version".to_string(),
            message: "本机未找到 git：查看版本/拉取代码需要它（可在 ⚙ 设置重新探测工具）"
                .to_string(),
        }]
    } else {
        Vec::new()
    };

    let job = Job {
        name: "build".to_string(),
        project: name.to_string(),
        description: Some("起始流程，可在编辑器中修改".to_string()),
        target: Some("local".to_string()),
        environment: None,
        // 作业级总闸不预设：起步流程编译/构建耗时不可预估，写死 60s 会把
        // mvn 这类慢构建掐死（真实踩坑）。需要总闸的场景在编辑器里自行加
        timeout: None,
        confirm: None,
        preconditions,
        handlers: Vec::new(),
        retry: None,
        on_failure: FailureAction::Stop,
        steps,
        working_dir: None,
        group: None,
        schedule: None,
    };
    // 起始 build.yaml 只在不存在时写入：重建同名工程时用户多半已改过该流程，
    // 模板覆盖会无声丢掉（与上面 project.yaml 的保留原则一致）
    let build_file = job_file_path(&dir, "build");
    if !build_file.exists() {
        crate::storage::files::save_yaml(&build_file, &job)?;
    }
    Ok(dir)
}

/// Windows 文件名非法字符替换为下划线。
/// 流程名（如 dev:h5）进 YAML 的 name 字段保留原名，仅文件名净化。
pub fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| if r#"\/:*?"<>|"#.contains(c) { '_' } else { c })
        .collect()
}

/// 归类链净化："/" 分隔的多级路径逐段净化，空段剔除；空串/全空白 → 空链。
/// UI 与落盘共用，保证同一个 category 值算出的目录路径一致。
pub fn sanitize_category_chain(category: Option<&str>) -> Vec<String> {
    category
        .map(|c| {
            c.split('/')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(sanitize_filename)
                .collect()
        })
        .unwrap_or_default()
}

/// 流程（job）文件路径：projects/<项目>/jobs/<流程名>.yaml（文件名经净化）。
/// 流程统一放 jobs/ 子目录——项目目录根留给 project.yaml，
/// 兼容旧布局（根目录 *.yaml 仍可被发现，见 files::discover_with_errors）
pub fn job_file_path(project_dir: &Path, job_name: &str) -> PathBuf {
    project_dir
        .join("jobs")
        .join(format!("{}.yaml", sanitize_filename(job_name)))
}

/// 新流程的起始步骤模板
/// 新流程的起始步骤模板
pub fn starter_steps() -> Vec<Step> {
    vec![Step {
        name: Some("新步骤".to_string()),
        tool: String::new(),
        command: "echo 新流程，开始编辑你的步骤".to_string(),
        step_type: StepType::Exec,
        enabled: true,
        ..Default::default()
    }]
}

/// git 仓库项目的起步步骤：版本信息 + 拉取最新。
/// 用普通步骤而非前置检查——步骤输出实时打印到控制台（git pull 进度可见）、
/// 可配超时 / 重试 / continue_on_error；前置检查只吃退出码、成功时输出不显示。
pub fn git_starter_steps() -> Vec<Step> {
    vec![
        Step {
            name: Some("查看当前版本".to_string()),
            tool: String::new(),
            command: "git log -1 --oneline".to_string(),
            step_type: StepType::Exec,
            enabled: true,
            ..Default::default()
        },
        Step {
            name: Some("拉取最新代码".to_string()),
            tool: String::new(),
            command: "git pull --ff-only".to_string(),
            step_type: StepType::Exec,
            enabled: true,
            ..Default::default()
        },
    ]
}

/// 示范步骤快捷构造（合集生成专用）
fn demo_step(name: &str, command: &str) -> Step {
    Step {
        name: Some(name.to_string()),
        command: command.to_string(),
        step_type: StepType::Exec,
        enabled: true,
        ..Default::default()
    }
}

/// 生成示范工程 example：七本合集（Git / 构建 / Linux 远端 / 发布 / 数据库 / 发版验证 / 定时任务），
/// 覆盖几乎全部步骤特性——目的不是执行，是当活文档：每本都能直接点
/// 「👁 预览」看变量解析 / 条件 / 守卫 / 上传清单的全貌。
/// 远端合集使用占位目标 demo-server（192.0.2.10 是文档保留地址，永不连通），
/// 在目标管理里把它改成真实服务器即可真正执行。
pub fn create_example_project() -> Result<()> {
    let dir = projects_dir().join("example");
    std::fs::create_dir_all(&dir)?;

    let mut targets = BTreeMap::new();
    targets.insert("local".to_string(), local_target());
    targets.insert(
        "demo-server".to_string(),
        Target {
            name: "demo-server".to_string(),
            target_type: TargetType::Ssh {
                // RFC 5737 文档保留地址：示范用，永远不会真的连上
                host: "192.0.2.10".to_string(),
                port: 22,
                user: "deploy".to_string(),
                auth: AuthMethod::None,
                host_key: None,
            },
            transport: None,
            work_root: Some("/opt/demo".to_string()),
            env: BTreeMap::new(),
            cred_key: None,
        },
    );

    let project = Project {
        name: "example".to_string(),
        description: Some(
            "示范工程：七本合集（Git / 构建 / Linux 远端 / 发布 / 数据库 / 发版验证 / 定时任务）展示各类步骤用法。\n\
             看「👁 预览」即可，无需真的执行；demo-server 是占位目标，改成真实机器就能跑"
                .to_string(),
        ),
        category: None,
        local_path: dir.to_string_lossy().to_string(),
        variables: [
            (
                "staging".to_string(),
                EnvironmentVariables {
                    vars: [
                        (
                            "REGISTRY".to_string(),
                            "registry-staging.internal:5000".to_string(),
                        ),
                        ("NAMESPACE".to_string(), "demo-staging".to_string()),
                        ("APP_NAME".to_string(), "demo-app".to_string()),
                        // 数据库连接信息（⑤ 数据库与压缩合集用；密码勿入变量——见该合集描述）
                        ("DB_HOST".to_string(), "127.0.0.1".to_string()),
                        ("DB_PORT".to_string(), "3306".to_string()),
                        ("DB_PG_PORT".to_string(), "5432".to_string()),
                        ("DB_USER".to_string(), "root".to_string()),
                        ("DB_NAME".to_string(), "demo-app".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                },
            ),
            (
                "prod".to_string(),
                EnvironmentVariables {
                    vars: [
                        ("REGISTRY".to_string(), "registry.internal:5000".to_string()),
                        ("NAMESPACE".to_string(), "demo-prod".to_string()),
                        ("APP_NAME".to_string(), "demo-app".to_string()),
                        ("DB_HOST".to_string(), "127.0.0.1".to_string()),
                        ("DB_PORT".to_string(), "3306".to_string()),
                        ("DB_PG_PORT".to_string(), "5432".to_string()),
                        ("DB_USER".to_string(), "root".to_string()),
                        ("DB_NAME".to_string(), "demo-app".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                },
            ),
        ]
        .into_iter()
        .collect(),
        tools: BTreeMap::new(),
        // mise 风格版本门禁演示：java 不满足要求时运行零步失败（预览里也会 ⚠）
        tools_require: [("java".to_string(), ">=17".to_string())]
            .into_iter()
            .collect(),
        jobs: vec![
            "① Git 合集".to_string(),
            "② 构建合集".to_string(),
            "③ Linux 远端合集".to_string(),
            "④ 发布合集".to_string(),
            "⑤ 数据库与压缩合集".to_string(),
            "⑥ 发版验证与自动回滚合集".to_string(),
            "⑦ 定时任务合集".to_string(),
        ],
        // 分组演示：本地构建 / 远端发布 各放两本；数据库运维 / 发版验证 / 定时巡检 独立成组
        groups: vec![
            "本地构建".to_string(),
            "远端发布".to_string(),
            "数据库运维".to_string(),
            "发版验证".to_string(),
            "定时巡检".to_string(),
        ],
        targets,
    };
    crate::storage::files::save_yaml(&dir.join("project.yaml"), &project)?;

    // ── ① Git 合集：变量 / 默认值 / ${VAR} / creates / 条件 / 未启用 / outputs / .env / 重试 ──
    let git_job = Job {
        name: "① Git 合集".to_string(),
        project: "example".to_string(),
        description: Some(
            "演示：变量拼 URL、|| 默认值、${VAR} 系统变量兜底、creates 重跑秒过、\n\
             when 条件、未启用步骤、outputs 捕获 → ${{ env.* }} 传递、\n\
             workspace/.env 产出约定、now 时间戳、步骤超时与重试"
                .to_string(),
        ),
        target: Some("local".to_string()),
        environment: Some("staging".to_string()),
        steps: vec![
            demo_step(
                "发版机环境速览（${VAR} 写法：变量表查不到时兜底系统环境变量）",
                "echo 当前用户 = ${USERNAME}",
            ),
            Step {
                creates: Some("demo/.git".to_string()),
                ..demo_step(
                    "克隆仓库（变量 + || 默认值；已克隆过则秒过）",
                    "git clone ${{ variables.REPO_URL || https://gitee.com/example/demo.git }} demo",
                )
            },
            Step {
                working_dir: Some("demo".to_string()),
                ..demo_step("拉取最新代码（working_dir 相对项目目录）", "git pull --ff-only")
            },
            Step {
                working_dir: Some("demo".to_string()),
                ..demo_step("查看工作区状态", "git status -s")
            },
            Step {
                working_dir: Some("demo".to_string()),
                condition: Some("${{ variables.NAMESPACE }} == demo-staging".to_string()),
                ..demo_step("切到测试分支（when 条件不满足则跳过）", "git switch develop")
            },
            Step {
                working_dir: Some("demo".to_string()),
                continue_on_error: true,
                ..demo_step(
                    "提交改动（continue_on_error：失败只黄灯不拦后续；${{ now.iso }} 人读时间戳）",
                    "git add -A && git commit -m \"demo @ ${{ now.iso }}\"",
                )
            },
            Step {
                outputs: [("TAG".to_string(), r"TAG=(\S+)".to_string())]
                    .into_iter()
                    .collect(),
                ..demo_step("生成版本号（outputs：正则捕获 stdout）", "cmd /C echo TAG=v1.0.1")
            },
            demo_step("引用上一步捕获的变量", "echo 本次版本 = ${{ env.TAG }}"),
            Step {
                condition: Some("${{ env.TAG == '' }}".to_string()),
                ..demo_step(
                    "空判断示例（== ''：TAG 为空才执行；本流程 TAG 已产出 → 演示跳过）",
                    "echo TAG 尚未产出，使用默认版本 v0.0.0",
                )
            },
            demo_step(
                "产出变量写法二：workspace/.env 约定（KEY=VALUE 行，步骤成功后引擎自动捕获）",
                "cmd /C echo CHANNEL=nightly 1> .env",
            ),
            demo_step(
                "读取 .env 产出（与 outputs 同一命名空间，均用 ${{ env.* }} 引用）",
                "echo 渠道 = ${{ env.CHANNEL }}",
            ),
            demo_step(
                "清理演示用 .env（残留会并入本项目后续所有运行的变量表）",
                "cmd /C if exist .env del .env",
            ),
            Step {
                timeout: Some(60),
                retry: Some(RetryConfig { max_attempts: 3, backoff_seconds: 5 }),
                ..demo_step("推送（超时 60s + 失败重试 3 次）", "git push origin HEAD")
            },
            Step {
                enabled: false,
                ..demo_step("未启用状态演示（enabled: false）", "git switch -c feature/demo")
            },
        ],
        group: Some("本地构建".to_string()),
        ..Default::default()
    };

    // ── ② 构建合集：前置检查 / 工具绑定 / 大超时 / creates / 步骤 env / pack / handlers / 整体重试 ──
    let build_job = Job {
        name: "② 构建合集".to_string(),
        project: "example".to_string(),
        description: Some(
            "演示：前置检查、工具绑定（tool 字段）、大步骤超时、creates 守卫、\n\
             条件路线选择、步骤 env（值也走变量替换）、outputs 捕获、\n\
             pack 打包（--exclude）、notify → handlers（变更才收尾）、\n\
             on_failure: retry 作业级整体重跑（配合 creates 只补失败部分）"
                .to_string(),
        ),
        target: Some("local".to_string()),
        environment: Some("staging".to_string()),
        preconditions: vec![Precondition {
            check: "java -version".to_string(),
            message: "本机未找到 java（工具版本门禁见 project.yaml 的 tools_require）".to_string(),
        }],
        // 作业级重试（§13.2）：失败从头重跑整个流程；上面 creates 守卫保证
        // 已完成的步骤（依赖已装、产物已在）重跑秒过，实际只补失败的部分
        on_failure: FailureAction::Retry,
        retry: Some(RetryConfig { max_attempts: 2, backoff_seconds: 30 }),
        steps: vec![
            Step {
                tool: "java".to_string(),
                ..demo_step(
                    "工具绑定（tool: java → 注入 tools.yaml 里该工具的 env；命令里的裸名优先解析到工具路径）",
                    "java -version",
                )
            },
            Step {
                timeout: Some(1800),
                creates: Some("target/*.jar".to_string()),
                notify: vec!["归档产物".to_string()],
                ..demo_step(
                    "Maven 构建（超时 30 分钟；产物已存在则跳过；完成后通知 handler）",
                    "mvn -B clean package -DskipTests",
                )
            },
            Step {
                condition: Some("${{ variables.BUILD_TOOL }} == gradle".to_string()),
                ..demo_step(
                    "Gradle 构建（BUILD_TOOL 未定义 → 条件不满足，演示跳过）",
                    "gradle clean bootJar",
                )
            },
            Step {
                timeout: Some(600),
                creates: Some("node_modules".to_string()),
                ..demo_step(
                    "前端安装依赖（工程声明 packageManager 时自动走 corepack）",
                    "pnpm install",
                )
            },
            Step {
                creates: Some("dist".to_string()),
                ..demo_step("前端构建", "pnpm build")
            },
            Step {
                env: [
                    ("BUILD_MODE".to_string(), "release".to_string()),
                    ("BUILD_TAG".to_string(), "demo-${{ now.date }}".to_string()),
                ]
                .into_iter()
                .collect(),
                ..demo_step(
                    "步骤环境变量（步骤 env 注入；值同样走 ${{ ... }} 变量替换）",
                    "echo 构建模式 = %BUILD_MODE%，标签 = %BUILD_TAG%",
                )
            },
            Step {
                outputs: [("JAR".to_string(), r"JAR=(\S+\.jar)".to_string())]
                    .into_iter()
                    .collect(),
                ..demo_step(
                    "捕获产物文件名（outputs）",
                    r"cmd /C for %f in (target\*.jar) do @echo JAR=%f",
                )
            },
            demo_step("引用捕获的产物路径", "echo 产物 = ${{ env.JAR }}"),
            Step {
                step_type: StepType::Pack,
                ..demo_step(
                    "打包产物（pack 步骤；--exclude 排除 *.original）",
                    "target -> release/app-${{ now.date }}.zip --exclude *.original",
                )
            },
        ],
        // handler 名必须与 notify 字符串完全相等（engine 按 name 全等匹配，见 handlers 执行块）
        handlers: vec![demo_step(
            "归档产物",
            r"cmd /C if not exist backup mkdir backup && copy target\*.jar backup\",
        )],
        group: Some("本地构建".to_string()),
        ..Default::default()
    };

    // ── ③ Linux 远端合集：远端命令 / 上传下载 / wait 三模式 / 步骤级目标 / 长任务配方 / 危险命令 ──
    let linux_job = Job {
        name: "③ Linux 远端合集".to_string(),
        project: "example".to_string(),
        description: Some(
            "演示：远端命令、targets.* 变量、步骤级 target 切回本地（混合流程）、\n\
             引擎侧 now 与服务器 $(date) 两种时间戳、upload（未变更自动跳过）、\n\
             pack 双格式（目标扩展名决定：.zip / .tar.gz，tar 保留可执行权限；\n\
             源以 /. 结尾 = tar -C 语义，条目无目录根）、\n\
             wait 三种探测（tcp / http / command）、长任务 fire-and-poll\n\
             （nohup 起飞 + fail_exit_code 轮询，见 docs/长任务配方.md）、download、危险命令 ⚠ 提醒。\n\
             demo-server 是占位目标（192.0.2.10）：先在 🎯 目标管理里改成真实机器"
                .to_string(),
        ),
        target: Some("demo-server".to_string()),
        environment: Some("staging".to_string()),
        steps: vec![
            demo_step("远端系统信息", "uname -sr && nproc && free -h"),
            demo_step(
                "目标字段速览（targets.* 直接引用目标配置的 host / port / user）",
                "echo ssh -p ${{ targets.demo-server.port }} ${{ targets.demo-server.user }}@${{ targets.demo-server.host }}",
            ),
            demo_step(
                "磁盘与发布目录准备（targets.* 变量取目标字段）",
                "df -h / && mkdir -p ${{ targets.demo-server.work_root }}/release",
            ),
            demo_step(
                "命令里用变量（staging 环境）",
                "echo 发布到 ${{ variables.NAMESPACE }} 的 ${{ variables.APP_NAME }}",
            ),
            demo_step(
                "两种时间戳（${{ now }} 引擎侧、整次运行同值；$(date) 远端 shell 现算）",
                "echo run=${{ now }} server=$(date '+%F %T')",
            ),
            Step {
                target: Some("local".to_string()),
                ..demo_step(
                    "本步切回发版机本地（步骤级 target 覆盖流程目标——混合流程的关键）",
                    "cmd /C if exist upload (dir /B upload) else echo upload 目录尚未生成（后面的本地 pack 步骤会创建）",
                )
            },
            Step {
                step_type: StepType::Upload,
                ..demo_step(
                    "上传单文件（sha256 未变更自动跳过传输）",
                    "target/app.jar -> release/app.jar",
                )
            },
            Step {
                step_type: StepType::Pack,
                ..demo_step(
                    "先打包目录（大量小文件先 pack 再传，快得多）",
                    "src -> upload/src.zip --exclude node_modules",
                )
            },
            Step {
                step_type: StepType::Upload,
                ..demo_step(
                    "上传压缩包（文件名带构建时间 ${{ now.date }}）",
                    "upload/src.zip -> release/src-${{ now.date }}.zip",
                )
            },
            demo_step(
                "远端解压",
                "cd ${{ targets.demo-server.work_root }}/release && unzip -o src-*.zip -d src",
            ),
            // 同一目录再走一遍 tar.gz：格式由 pack 目标扩展名决定，
            // tar 保留可执行权限（Windows 打 zip 到 Linux 解压会丢 +x）
            Step {
                step_type: StepType::Pack,
                ..demo_step(
                    "打包为 tar.gz（目标扩展名决定格式；tar 保留可执行权限）",
                    "src -> upload/src.tar.gz --exclude node_modules",
                )
            },
            Step {
                step_type: StepType::Upload,
                ..demo_step(
                    "上传 tar.gz（格式语义同 zip：包里是 src/… 目录根）",
                    "upload/src.tar.gz -> release/src-${{ now.date }}.tar.gz",
                )
            },
            demo_step(
                "远端解压 tar.gz（解出的 .sh / 二进制自带 +x，可直接执行）",
                "cd ${{ targets.demo-server.work_root }}/release && mkdir -p src-tgz && tar -xzf src-*.tar.gz -C src-tgz",
            ),
            // 源以 /. 结尾 = tar -C dir . 语义：条目不带目录根，
            // 远端 tar -xzf -C 直接铺文件，不多套一层目录（zip / tar.gz 同一语义）
            Step {
                step_type: StepType::Pack,
                ..demo_step(
                    "打包目录内容（源以 /. 结尾 = tar -C 语义：条目无目录根）",
                    "src/. -> upload/app.tar.gz --exclude node_modules",
                )
            },
            Step {
                step_type: StepType::Upload,
                ..demo_step("上传（包顶层即文件，无 dist/ 嵌套）", "upload/app.tar.gz -> release/app-${{ now.date }}.tar.gz")
            },
            demo_step(
                "远端解包（-C 直接铺进目录：/opt/app 即文件本体）",
                "cd ${{ targets.demo-server.work_root }}/release && mkdir -p app && tar -xzf app-*.tar.gz -C app",
            ),
            Step {
                step_type: StepType::Wait,
                wait: Some(WaitProbe {
                    mode: WaitMode::Tcp,
                    target: "${{ targets.demo-server.host }}:8080".to_string(),
                    interval_seconds: 5,
                    fail_exit_code: None,
                }),
                ..demo_step("等待端口就绪（wait tcp，从发版机探测）", "")
            },
            Step {
                step_type: StepType::Wait,
                wait: Some(WaitProbe {
                    mode: WaitMode::Http,
                    target: "http://${{ targets.demo-server.host }}:8080/health".to_string(),
                    interval_seconds: 5,
                    fail_exit_code: None,
                }),
                ..demo_step("HTTP 健康探测（wait http，2xx 即就绪）", "")
            },
            Step {
                step_type: StepType::Wait,
                wait: Some(WaitProbe {
                    mode: WaitMode::Command,
                    target: "curl -sf http://127.0.0.1:8080/health".to_string(),
                    interval_seconds: 10,
                    fail_exit_code: None,
                }),
                ..demo_step("命令探测（wait command，在目标机上执行）", "")
            },
            Step {
                step_type: StepType::Download,
                ..demo_step(
                    "下载远端日志（download + sha256 校验）",
                    "logs/app.log -> downloaded/app.log",
                )
            },
            // 长任务配方（fire-and-poll，详见 docs/长任务配方.md）：
            // 远端脚本自维护 status 三态文件，SSH 只当遥控器，断了不连带
            demo_step(
                "起飞远端长任务（nohup 后台：SSH 断开 / 步骤超时杀 plink 都不连带任务）",
                "nohup /opt/demo/scripts/backup.sh > /dev/null 2>&1 & echo started",
            ),
            Step {
                step_type: StepType::Wait,
                timeout: Some(7200),
                wait: Some(WaitProbe {
                    mode: WaitMode::Command,
                    // 探测码约定：0=就绪 1=还在跑 2=任务已死（fail_exit_code 立即失败）
                    target: r#"s=$(cat /opt/demo/backup/status 2>/dev/null || echo running); [ "$s" = success ] && exit 0; [ "$s" = failed ] && exit 2; exit 1"#.to_string(),
                    interval_seconds: 30,
                    fail_exit_code: Some(2),
                }),
                ..demo_step("轮询长任务状态（fail_exit_code: 2 → failed 立即失败，不烧完超时）", "")
            },
            demo_step("危险命令演示（执行前与预览都会 ⚠ 提醒）", "rm -rf /tmp/demo-cache"),
        ],
        group: Some("远端发布".to_string()),
        ..Default::default()
    };

    // ── ④ 发布合集：确认门 / 前置检查 / 备份 / 重试 / notify / 等待健康 / 台账 ──
    let deploy_job = Job {
        name: "④ 发布合集".to_string(),
        project: "example".to_string(),
        description: Some(
            "演示：人工确认门（运行前输入「发布」）、前置检查、作业级超时、\n\
             now 时间戳备份、!= 条件（非生产才跑的步骤）、continue_on_error 容错、\n\
             上传真变更才触发 handler 清理、run.id 发布台账（与控制台日志同名可追溯）"
                .to_string(),
        ),
        target: Some("demo-server".to_string()),
        environment: Some("prod".to_string()),
        timeout: Some(600),
        confirm: Some("发布".to_string()),
        preconditions: vec![
            Precondition {
                check: r"cmd /C if exist target\app.jar (exit 0) else (exit 1)".to_string(),
                message: "构建产物 target/app.jar 不存在——先跑「② 构建合集」".to_string(),
            },
            Precondition {
                check: "git --version".to_string(),
                message: "发版机缺少 git".to_string(),
            },
        ],
        steps: vec![
            demo_step(
                "备份当前版本（${{ now }} 做时间戳后缀：紧凑无空格，适合文件名）",
                "cp -a /opt/demo/app.jar /opt/demo/backup/app-${{ now }}.jar",
            ),
            Step {
                condition: Some("${{ variables.NAMESPACE }} != demo-prod".to_string()),
                ..demo_step(
                    "调试信息采集（!= 条件：本流程选了 prod 变量组 → 本步跳过不执行）",
                    "curl -s http://127.0.0.1:8080/debug/stats -o /tmp/last-debug.json",
                )
            },
            Step {
                continue_on_error: true,
                ..demo_step(
                    "停止旧服务（首次部署没有服务也不拦）",
                    "systemctl stop demo-app",
                )
            },
            Step {
                step_type: StepType::Upload,
                notify: vec!["清理旧备份".to_string()],
                ..demo_step(
                    "上传新版本（内容未变更自动跳过 → 不触发 handler）",
                    "target/app.jar -> /opt/demo/app.jar",
                )
            },
            Step {
                timeout: Some(120),
                retry: Some(RetryConfig { max_attempts: 3, backoff_seconds: 5 }),
                ..demo_step("启动服务（失败重试 3 次）", "systemctl start demo-app")
            },
            Step {
                step_type: StepType::Wait,
                timeout: Some(120),
                wait: Some(WaitProbe {
                    mode: WaitMode::Tcp,
                    target: "${{ targets.demo-server.host }}:8080".to_string(),
                    interval_seconds: 5,
                    fail_exit_code: None,
                }),
                ..demo_step("等待健康检查通过（总限 2 分钟）", "")
            },
            demo_step("验证运行版本", "curl -s http://127.0.0.1:8080/version"),
            demo_step(
                "记录发布台账（run.id 与控制台日志同名，整次运行可追溯）",
                "echo ${{ now.iso }} run=${{ run.id }} >> ${{ targets.demo-server.work_root }}/release.log",
            ),
        ],
        // handler 名必须与 notify 字符串完全相等（engine 按 name 全等匹配，见 handlers 执行块）
        handlers: vec![demo_step(
            "清理旧备份",
            "ls -t /opt/demo/backup/app-*.jar | tail -n +6 | xargs -r rm",
        )],
        group: Some("远端发布".to_string()),
        ..Default::default()
    };

    // ── ⑤ 数据库与压缩合集：第三方 CLI 工具（mysqldump / pg_dump / 7z）的活文档 ──
    // 连接信息走变量组（不写死在命令里）；密码走 secret_env 凭据注入——运行时从
    // Windows Credential Manager 取值，不进命令行、不落 YAML。
    // 先存密码：remote-build set-password db/demo-mysql <密码>（pg 同理 db/demo-pg）。
    // 工具未安装时运行自检零步失败 + 人话（在 ⚙ 设置 → 🔧 工具管理 配路径或重新探测）
    let db_job = Job {
        name: "⑤ 数据库与压缩合集".to_string(),
        project: "example".to_string(),
        description: Some(
            "演示：第三方 CLI 工具绑定（mysqldump / pg_dump / 7z）、连接信息走变量组、\n\
             secret_env 凭据注入（密码不进命令行 / 不落 YAML）、now 时间戳备份文件名。\n\
             先存密码：remote-build set-password db/demo-mysql <密码>（pg 同理 db/demo-pg）。\n\
             工具未装时运行自检会零步失败并给出配置指引"
                .to_string(),
        ),
        target: Some("local".to_string()),
        environment: Some("staging".to_string()),
        steps: vec![
            demo_step(
                "准备备份目录",
                "cmd /C if not exist backup mkdir backup",
            ),
            Step {
                tool: "mysqldump".to_string(),
                secret_env: [("MYSQL_PWD".to_string(), "db/demo-mysql".to_string())]
                    .into_iter()
                    .collect(),
                retry: Some(RetryConfig { max_attempts: 2, backoff_seconds: 5 }),
                ..demo_step(
                    "MySQL 全量备份（--single-transaction 不锁表；密码经凭据注入 MYSQL_PWD）",
                    "mysqldump -h ${{ variables.DB_HOST }} -P ${{ variables.DB_PORT }} \
                     -u ${{ variables.DB_USER }} --single-transaction ${{ variables.DB_NAME }} \
                     > backup/mysql-${{ now.date }}.sql",
                )
            },
            Step {
                tool: "pg_dump".to_string(),
                secret_env: [("PGPASSWORD".to_string(), "db/demo-pg".to_string())]
                    .into_iter()
                    .collect(),
                retry: Some(RetryConfig { max_attempts: 2, backoff_seconds: 5 }),
                ..demo_step(
                    "PostgreSQL 备份（密码经凭据注入 PGPASSWORD）",
                    "pg_dump -h ${{ variables.DB_HOST }} -p ${{ variables.DB_PG_PORT }} \
                     -U ${{ variables.DB_USER }} -f backup/pg-${{ now.date }}.sql ${{ variables.DB_NAME }}",
                )
            },
            Step {
                tool: "7z".to_string(),
                ..demo_step(
                    "7z 压缩备份（更高压缩率 / 加密 -p；内置 pack 已覆盖 zip / tar.gz 零依赖场景）",
                    "7z a -t7z backup/db-${{ now.date }}.7z backup/*.sql",
                )
            },
        ],
        group: Some("数据库运维".to_string()),
        ..Default::default()
    };

    // ── ⑥ 发版验证与自动回滚合集：步骤间传参 + when 条件分叉 + notify → handlers 收尾 ──
    // 完整走一遍「发版 → 验证 → 按结果分叉」的经典链路：备份立足点 → 上传 → 重启 →
    // 等健康 → 统计日志错误数（outputs 正则捕获）→ 两个 when 步骤二选一 → 各自通知对应 handler。
    let verify_job = Job {
        name: "⑥ 发版验证与自动回滚合集".to_string(),
        project: "example".to_string(),
        description: Some(
            "演示：步骤间传参完整链路（outputs 正则捕获 stdout → ${{ env.* }} 引用）+ \n\
             when 条件分叉（== / !=，暂无 > / < 数值比较）+ notify → handlers 收尾通知。\n\
             统计最近 5000 行日志的 ERROR 数：0 → 分支① 发版成功；非 0 → 分支② 自动回滚。\n\
             回滚用 ${{ now }} 精确取回本次运行打的备份（now 一次运行同值）。\n\
             统计步骤失败 / 未捕获时变量为空串：== 0 不成立、!= 0 成立 → 恒走回滚（fail-safe）。\n\
             notify 引用的 handler 名字必须与 handlers 里的步骤名完全一致，否则告警且不执行。\n\
             demo-server 是占位目标（192.0.2.10）：先在 🎯 目标管理里改成真实机器"
                .to_string(),
        ),
        target: Some("demo-server".to_string()),
        environment: Some("prod".to_string()),
        steps: vec![
            demo_step(
                "备份当前版本（${{ now }} 做后缀：一次运行同值 → 回滚步骤能用同一后缀取回）",
                "mkdir -p ${{ targets.demo-server.work_root }}/backup && cp -a ${{ targets.demo-server.work_root }}/app.jar ${{ targets.demo-server.work_root }}/backup/app-${{ now }}.jar",
            ),
            Step {
                step_type: StepType::Upload,
                ..demo_step(
                    "上传新版本（产物路径/文件名可与前面步骤的 outputs 传参拼接）",
                    "target/app.jar -> ${{ targets.demo-server.work_root }}/app.jar",
                )
            },
            demo_step("重启服务", "systemctl restart demo-app"),
            Step {
                step_type: StepType::Wait,
                timeout: Some(120),
                wait: Some(WaitProbe {
                    mode: WaitMode::Tcp,
                    target: "${{ targets.demo-server.host }}:8080".to_string(),
                    interval_seconds: 5,
                    fail_exit_code: None,
                }),
                ..demo_step("等待端口就绪（wait tcp，总限 2 分钟）", "")
            },
            Step {
                outputs: [("HIT_COUNT".to_string(), r"HITS=(\S+)".to_string())]
                    .into_iter()
                    .collect(),
                ..demo_step(
                    "统计最近 5000 行日志的 ERROR 数（outputs 正则捕获 stdout → HIT_COUNT；\n\
                     管道尾是 xargs → grep -c 零匹配的退出码 1 不影响本步成功）",
                    r#"tail -n 5000 ${{ targets.demo-server.work_root }}/logs/app.log | grep -c ERROR | xargs echo HITS="#,
                )
            },
            Step {
                condition: Some("${{ env.HIT_COUNT }} == 0".to_string()),
                notify: vec!["发版成功通知".to_string()],
                ..demo_step(
                    "分支①：0 个错误 → 发版成功（when 值比较；未命中则本步跳过）",
                    "echo '发版成功 ✅ 最近 5000 行日志无 ERROR'",
                )
            },
            Step {
                condition: Some("${{ env.HIT_COUNT }} != 0".to_string()),
                notify: vec!["已自动回滚通知".to_string()],
                ..demo_step(
                    "分支②：有错误 → 自动回滚（条件只有 == / !=，> 0 写作 != 0）",
                    "cp -a ${{ targets.demo-server.work_root }}/backup/app-${{ now }}.jar ${{ targets.demo-server.work_root }}/app.jar && systemctl restart demo-app && echo '发版失败，已自动回滚 🔴'",
                )
            },
        ],
        handlers: vec![
            demo_step(
                "发版成功通知",
                r#"echo "[$(date '+%F %T')] run=${{ run.id }} 发版成功 ✅（真实场景：换成钉钉 / 企微 webhook curl）""#,
            ),
            demo_step(
                "已自动回滚通知",
                r#"echo "[$(date '+%F %T')] run=${{ run.id }} 发版失败，已自动回滚 🔴（真实场景：换成钉钉 / 企微 webhook curl）""#,
            ),
        ],
        group: Some("发版验证".to_string()),
        ..Default::default()
    };

    // ── ⑦ 定时任务合集：schedule 定时触发 + 每日拉日志扫错 + 有错才通知 ──
    // 活文档演示：schedule 默认 enabled: false（真开起来每天凌晨 3 点会对占位目标
    // 跑一次失败运行）；cron 语义 / 与 confirm 互斥 / 不补跑等约定见 scheduler 模块。
    let schedule_job = Job {
        name: "⑦ 定时任务合集".to_string(),
        project: "example".to_string(),
        description: Some(
            "演示：schedule 定时触发（GUI 运行期间到点自动启动，此处默认暂停）+ \n\
             每日巡检链路——download 拉日志留档 → 统计 ERROR 数（outputs 捕获）→\n\
             when 分支：0 条静默通过；非 0 → notify → handler 告警通知。\n\
             cron 5 段「分 时 日 月 周」或 @daily / @weekly / @hourly / @monthly。\n\
             与 confirm 互斥（带确认门的流程不能定时）；错过 >5 分钟的触发不补跑。\n\
             demo-server 是占位目标（192.0.2.10）：先在 🎯 目标管理里改成真实机器"
                .to_string(),
        ),
        target: Some("demo-server".to_string()),
        environment: Some("prod".to_string()),
        // schedule 默认关：示范工程不该真的每天定时跑；要体验把 enabled 改 true 即可
        schedule: Some(crate::models::JobSchedule {
            cron: "0 3 * * *".to_string(),
            enabled: false,
        }),
        steps: vec![
            Step {
                step_type: StepType::Download,
                ..demo_step(
                    "拉取应用日志留档（download + sha256 校验；文件名带日期防覆盖）",
                    "logs/app.log -> downloaded/app-${{ now.date }}.log",
                )
            },
            Step {
                outputs: [("HIT_COUNT".to_string(), r"HITS=(\S+)".to_string())]
                    .into_iter()
                    .collect(),
                ..demo_step(
                    "统计最近 5000 行日志的 ERROR 数（outputs 正则捕获 stdout → HIT_COUNT；\n\
                     管道尾是 xargs → grep -c 零匹配的退出码 1 不影响本步成功）",
                    r#"tail -n 5000 ${{ targets.demo-server.work_root }}/logs/app.log | grep -c ERROR | xargs echo HITS="#,
                )
            },
            Step {
                condition: Some("${{ env.HIT_COUNT }} == 0".to_string()),
                ..demo_step(
                    "分支①：0 个 ERROR → 一切正常（when 值比较；静默通过不通知）",
                    "echo '✅ 每日巡检通过：最近 5000 行日志无 ERROR'",
                )
            },
            Step {
                condition: Some("${{ env.HIT_COUNT }} != 0".to_string()),
                notify: vec!["错误告警".to_string()],
                ..demo_step(
                    "分支②：有 ERROR → 触发告警（notify → handlers 名字必须完全相等）",
                    "echo '🔴 巡检发现 ERROR，触发告警通知'",
                )
            },
        ],
        handlers: vec![demo_step(
            "错误告警",
            r#"echo "[$(date '+%F %T')] run=${{ run.id }} 定时巡检发现 ERROR（真实场景：换成钉钉 / 企微 webhook curl）""#,
        )],
        group: Some("定时巡检".to_string()),
        ..Default::default()
    };

    for (file, job) in [
        ("git.yaml", git_job),
        ("build.yaml", build_job),
        ("linux.yaml", linux_job),
        ("deploy.yaml", deploy_job),
        ("db.yaml", db_job),
        ("verify.yaml", verify_job),
        ("schedule.yaml", schedule_job),
    ] {
        crate::storage::files::save_yaml(&dir.join("jobs").join(file), &job)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 项目校验（§9.4）
// ---------------------------------------------------------------------------

pub fn validate_project(project: &Project) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    let path = Path::new(&project.local_path);

    if !path.exists() {
        issues.push(ValidationIssue::Error {
            field: "local_path".to_string(),
            message: format!(
                "目录不存在: {}，请检查路径或先 git clone",
                project.local_path
            ),
        });
    } else if !path.join(".git").exists() {
        issues.push(ValidationIssue::Warning {
            field: "local_path".to_string(),
            message: "目录不是 git 仓库，部分步骤可能异常".to_string(),
        });
    }
    issues
}

/// 读仓库当前分支（供项目树悬停显示）：直接解析 `.git/HEAD`，不派生 git 进程——
/// 悬停这类轻展示经不起子进程 + git 启动的开销。
/// - 普通仓库：`.git/HEAD` = `ref: refs/heads/<分支>`
/// - worktree：`.git` 是文件（`gitdir: <路径>`），顺着指向读真实目录的 HEAD
/// - 游离 HEAD：HEAD 是裸哈希，返回短哈希提示
/// - 读不到（非仓库 / 权限）返回 None
pub fn current_branch(dir: &Path) -> Option<String> {
    let dot_git = dir.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let s = std::fs::read_to_string(&dot_git).ok()?;
        let p = Path::new(s.trim().strip_prefix("gitdir:")?.trim());
        // worktree 的 gitdir 可能是相对路径（相对 .git 文件所在目录）
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            dir.join(p)
        }
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        Some(branch.to_string())
    } else if head.len() >= 7 && head.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(format!("（游离 HEAD {}）", &head[..7]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 两个用例都依赖 REMOTE_BUILD_HOME 环境变量，合并为单个测试顺序执行，
    /// 避免并行测试互相改环境变量。
    #[test]
    fn project_entry_and_job_name_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("rbs_proj_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::env::set_var("REMOTE_BUILD_HOME", &tmp);

        // ── create_project_entry 生成 project.yaml + jobs/build.yaml ──
        let code_dir = tmp.join("code");
        std::fs::create_dir_all(&code_dir).unwrap();
        let dir = create_project_entry_in(None, "demo", &code_dir).unwrap();

        let build_path = job_file_path(&dir, "build");
        assert!(build_path.exists(), "{}", build_path.display());
        assert!(
            !dir.join("build.yaml").exists(),
            "起步流程应在新布局 jobs/ 下"
        );
        let p: Project = crate::storage::files::load_yaml(&dir.join("project.yaml")).unwrap();
        assert_eq!(p.name, "demo");
        assert_eq!(p.local_path, code_dir.to_string_lossy().to_string());
        let j: Job = crate::storage::files::load_yaml(&build_path).unwrap();
        assert_eq!(j.steps.len(), 1);
        assert!(j.steps[0].enabled);

        // ── git 仓库目录（有 .git）→ 起步流程自带「版本信息 + 拉取最新」+ git 前置 ──
        let git_dir = tmp.join("gitcode");
        std::fs::create_dir_all(git_dir.join(".git")).unwrap();
        let gdir = create_project_entry_in(None, "gdemo", &git_dir).unwrap();
        let gj: Job = crate::storage::files::load_yaml(&job_file_path(&gdir, "build")).unwrap();
        assert_eq!(gj.steps.len(), 2, "{:?}", gj.steps);
        assert_eq!(gj.steps[0].command, "git log -1 --oneline");
        assert_eq!(gj.steps[1].command, "git pull --ff-only");
        assert_eq!(gj.preconditions.len(), 1, "{:?}", gj.preconditions);
        assert_eq!(gj.preconditions[0].check, "git --version");

        // ── dev:h5 这类自由命名：文件名净化为 dev_h5.yaml，name 保留冒号 ──
        let job = Job {
            name: "deploy-dev:h5".to_string(),
            project: "demo".to_string(),
            steps: starter_steps(),
            ..Default::default()
        };
        crate::storage::files::save_yaml(&job_file_path(&dir, "deploy-dev:h5"), &job).unwrap();

        let found = crate::storage::files::discover_projects(&projects_dir());
        let entry = found.iter().find(|p| p.project.name == "demo").unwrap();
        let je = entry
            .jobs
            .iter()
            .find(|j| j.job.name == "deploy-dev:h5")
            .expect("应能按原名发现流程");
        assert_eq!(je.path.file_name().unwrap(), "deploy-dev_h5.yaml");

        // ── 示范工程：七本合集生成、可解析、能被发现 ──
        create_example_project().unwrap();
        let ex_dir = projects_dir().join("example");
        let p: Project = crate::storage::files::load_yaml(&ex_dir.join("project.yaml")).unwrap();
        assert!(p.targets.contains_key("local"));
        assert!(p.targets.contains_key("demo-server"), "远端合集占位目标");
        let mut names = Vec::new();
        for f in [
            "git.yaml",
            "build.yaml",
            "linux.yaml",
            "deploy.yaml",
            "db.yaml",
            "verify.yaml",
            "schedule.yaml",
        ] {
            let j: Job = crate::storage::files::load_yaml(&ex_dir.join("jobs").join(f)).unwrap();
            assert!(!j.steps.is_empty(), "{f} 应有示范步骤");
            names.push(j.name);
        }
        assert_eq!(p.jobs, names, "project.yaml 的 jobs 列表与合集文件一致");
        // 分组演示：git/build → 本地构建；linux/deploy → 远端发布；
        // db → 数据库运维；verify → 发版验证；schedule → 定时巡检（YAML 往返保真）
        assert_eq!(
            p.groups,
            vec![
                "本地构建".to_string(),
                "远端发布".to_string(),
                "数据库运维".to_string(),
                "发版验证".to_string(),
                "定时巡检".to_string()
            ]
        );
        let g: Job =
            crate::storage::files::load_yaml(&ex_dir.join("jobs").join("git.yaml")).unwrap();
        assert_eq!(g.group.as_deref(), Some("本地构建"));
        let d: Job =
            crate::storage::files::load_yaml(&ex_dir.join("jobs").join("deploy.yaml")).unwrap();
        assert_eq!(d.group.as_deref(), Some("远端发布"));
        let db: Job =
            crate::storage::files::load_yaml(&ex_dir.join("jobs").join("db.yaml")).unwrap();
        assert_eq!(db.group.as_deref(), Some("数据库运维"));
        assert_eq!(db.steps[1].tool, "mysqldump", "第三方 CLI 工具绑定演示");

        // 干跑预览 Linux 合集：占位目标/变量应全部解析（无「未定义」警告），
        // upload 相对路径应拼上 demo-server 的 work_root /opt/demo
        let linux_job: Job =
            crate::storage::files::load_yaml(&ex_dir.join("jobs").join("linux.yaml")).unwrap();
        let input = crate::engine::RunInput {
            project: p.clone(),
            job: linux_job,
            tools: BTreeMap::new(),
            all_targets: effective_targets(&p),
            from_step: 0,
            only_step: None,
            run_id: String::new(),
            default_step_timeout: crate::engine::DEFAULT_STEP_TIMEOUT,
            cancel_tx: None,
        };
        let previews = crate::engine::preview_job(&input);
        for pv in &previews {
            for w in &pv.warnings {
                assert!(!w.contains("未定义"), "示范步骤不应有未定义引用: {w}");
            }
        }
        let upload = previews
            .iter()
            .flat_map(|pv| pv.uploads.iter())
            .find(|(l, _, _)| l.ends_with("app.jar"))
            .expect("应有 app.jar 上传示范");
        assert!(
            upload.1.starts_with("/opt/demo/"),
            "相对远端路径拼 work_root: {}",
            upload.1
        );

        // ── merge_detection：探测不到 putty 时清理自动探测的旧条目 ──
        // （内置捆绑目录时代写入 tools.yaml 的残留，会在目标面板一直刷出来）
        let mut file = load_tools().unwrap_or_default();
        let auto = Tool {
            name: "putty".into(),
            tool_type: ToolType::Custom,
            command: "E:/dev/tools/putty/pscp.exe".into(),
            version: Some("0.79".into()),
            version_check: None,
            detected_from: Some("builtin".into()),
            env: BTreeMap::new(),
        };
        file.tools.insert("putty".to_string(), auto);
        save_tools(&file).unwrap();
        let report = DetectionReport {
            tools: Vec::new(),
            putty: Default::default(),
        };
        merge_detection(&report).unwrap();
        let t = load_tools().unwrap();
        assert!(
            !t.tools.contains_key("putty"),
            "自动探测的 putty 条目应被清理: {:?}",
            t.tools.keys()
        );

        // 手动添加的 putty（detected_from = None）保留
        let manual = Tool {
            name: "putty".into(),
            tool_type: ToolType::Custom,
            command: "D:/tools/putty/pscp.exe".into(),
            version: None,
            version_check: None,
            detected_from: None,
            env: BTreeMap::new(),
        };
        file.tools.insert("putty".to_string(), manual);
        save_tools(&file).unwrap();
        merge_detection(&report).unwrap();
        let t = load_tools().unwrap();
        assert!(
            t.tools.get("putty").map(|p| p.command.as_str()) == Some("D:/tools/putty/pscp.exe"),
            "手动 putty 条目应保留: {:?}",
            t.tools.get("putty")
        );

        // ── 同名重建（换 git 地址重新克隆 / 本地目录重建）：只更新 local_path，
        // 变量组 / 用户改过的 build 流程不被起始模板覆盖（真实踩坑：重建后变量组全没）──
        let mut demo_proj: Project =
            crate::storage::files::load_yaml(&dir.join("project.yaml")).unwrap();
        demo_proj.variables.insert(
            "prod".to_string(),
            EnvironmentVariables {
                vars: [("DEPLOY_DIR".to_string(), "/opt/demo".to_string())].into(),
            },
        );
        crate::storage::files::save_yaml(&dir.join("project.yaml"), &demo_proj).unwrap();
        let mut user_build: Job =
            crate::storage::files::load_yaml(&job_file_path(&dir, "build")).unwrap();
        user_build.steps.push(Step {
            name: Some("用户加的步骤".to_string()),
            command: "echo 用户改过".to_string(),
            ..Default::default()
        });
        let user_step_count = user_build.steps.len();
        crate::storage::files::save_yaml(&job_file_path(&dir, "build"), &user_build).unwrap();

        let new_code = tmp.join("newcode");
        std::fs::create_dir_all(&new_code).unwrap();
        let rdir = create_project_entry_in(None, "demo", &new_code).unwrap();
        assert_eq!(rdir, dir, "同名同归类 → 同一配置目录");
        let p2: Project = crate::storage::files::load_yaml(&dir.join("project.yaml")).unwrap();
        assert_eq!(
            p2.local_path,
            new_code.to_string_lossy(),
            "落点跟随新目录"
        );
        assert!(
            p2.variables.contains_key("prod"),
            "重建不得清空变量组: {:?}",
            p2.variables
        );
        let build2: Job = crate::storage::files::load_yaml(&job_file_path(&dir, "build")).unwrap();
        assert_eq!(
            build2.steps.len(),
            user_step_count,
            "用户改过的 build 流程不被起始模板覆盖"
        );

        let _ = std::fs::remove_dir_all(&tmp);
        std::env::remove_var("REMOTE_BUILD_HOME");
    }

    /// current_branch：普通仓库取分支名；游离 HEAD 取短哈希提示；
    /// 非仓库返回 None。本机无 git 时只跑 None 分支。
    #[test]
    fn current_branch_reads_git_head() {
        // 非仓库目录 → None
        let tmp = std::env::temp_dir().join(format!("rbs_branch_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        assert_eq!(current_branch(&tmp), None);

        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            let _ = std::fs::remove_dir_all(&tmp);
            return;
        }
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&tmp)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} 失败: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        assert_eq!(current_branch(&tmp).as_deref(), Some("main"));

        // 游离 HEAD：返回短哈希提示（含「游离」字样）
        std::fs::write(tmp.join("a.txt"), "a").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-m",
            "init",
        ]);
        git(&["checkout", "--detach"]);
        let detached = current_branch(&tmp).unwrap();
        assert!(detached.contains("游离"), "游离 HEAD 应有提示: {detached}");

        // 造一个 worktree：.git 是文件（gitdir: …），也应能读到分支名
        git(&["worktree", "add", "wt", "-b", "feature/wt"]);
        let wt_branch = current_branch(&tmp.join("wt")).unwrap();
        assert_eq!(wt_branch, "feature/wt");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 配置目录计算：链逐段净化后 join；空链 = 平铺根。
    /// 新建 / 搬移 / 改名三处共用本函数，字段与目录不一致的错位从这里防住
    #[test]
    fn project_config_dir_joins_sanitized_chain() {
        let root = Path::new("R");
        assert_eq!(project_config_dir(root, None, "demo"), Path::new("R/demo"));
        assert_eq!(
            project_config_dir(root, Some(""), "demo"),
            Path::new("R/demo"),
            "空串视同平铺"
        );
        assert_eq!(
            project_config_dir(root, Some(" yudao / 后台 "), "api工程"),
            Path::new("R/yudao/后台/api工程"),
            "逐段 trim、层级不限"
        );
        assert_eq!(
            project_config_dir(root, Some("a//b"), "x"),
            Path::new("R/a/b/x"),
            "空段剔除"
        );
        assert_eq!(
            project_config_dir(root, Some("a/b:c"), "x"),
            Path::new("R/a/b_c/x"),
            "段内非法字符净化（不破坏 / 分隔结构）"
        );
    }

    /// remap_local_path：配置拷到别的机器后 local_path 还指着创建机器的用户目录，
    /// 应重映射到本机 workspace；~ 展开、大小写/分隔符变体、普通路径不动各有行为
    #[test]
    fn remap_local_path_relocates_foreign_workspace() {
        // 拷贝来的绝对路径（用户名特意选不存在的，路径本机必然没有）
        let foreign = r"C:\Users\nobody-xyz\.remote-build\workspace\city-update-manage-web";
        assert_eq!(
            remap_local_path(foreign),
            workspace_dir()
                .join("city-update-manage-web")
                .to_string_lossy()
        );
        // 正斜杠 + 大小写变体同样识别
        assert_eq!(
            remap_local_path("D:/data/.Remote-Build/Workspace/demo"),
            workspace_dir().join("demo").to_string_lossy()
        );
        // 指向 workspace 根本身（无尾段）→ 本机 workspace 根，不带尾随分隔符
        assert_eq!(
            remap_local_path("C:/Users/nobody-xyz/.remote-build/workspace"),
            workspace_dir().to_string_lossy()
        );
        // `~/` 可移植写法 → 当前用户主目录
        let home = dirs::home_dir().unwrap();
        assert_eq!(
            remap_local_path("~/ws/demo"),
            home.join("ws/demo").to_string_lossy()
        );
        // 普通路径（无 workspace 标记）原样返回；空串原样
        assert_eq!(remap_local_path(r"D:\ws\demo"), r"D:\ws\demo");
        assert_eq!(remap_local_path(""), "");
    }
}
