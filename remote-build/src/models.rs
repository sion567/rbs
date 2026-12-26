//! 核心数据模型（设计文档 §3 / §4.2 / §9.4）。
//!
//! serde 命名约定（v0.4 §3）：
//! - struct 字段统一 snake_case（serde 默认，与 YAML 一致）
//! - 出现在 YAML 中的枚举值统一 kebab-case，显式标注 `#[serde(rename_all = "kebab-case")]`
//! - 仅内部传输的结构（LogEvent / StepResult）不做序列化约束

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashMap};

/// yaml_serde（serde_yaml 后继，YAML 官方组织维护）对 derive 枚举会输出 YAML tag（如 `!exec`），而文档约定 YAML 使用
/// 纯字符串值（`step_type: exec`）。此宏生成与 `#[serde(rename_all = "kebab-case")]`
/// 等价的手写实现：序列化为字符串、从字符串解析，字面量即 kebab-case 值。
macro_rules! kebab_string_enum {
    ($name:ident { $($variant:ident => $literal:literal),+ $(,)? }) => {
        impl $name {
            /// YAML 中的字符串形式
            pub fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $literal),+ }
            }

            pub fn parse_opt(s: &str) -> Option<Self> {
                match s { $($literal => Some($name::$variant),)+ _ => None }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = <String as serde::Deserialize>::deserialize(deserializer)?;
                Self::parse_opt(&s).ok_or_else(|| {
                    serde::de::Error::custom(format!(
                        "未知值: {s}（期望: {}）",
                        [$($literal),+].join(" / ")
                    ))
                })
            }
        }
    };
}

// ---------------------------------------------------------------------------
// Project（§3.1）
// ---------------------------------------------------------------------------

/// YAML 序列化顺序敏感的 map 统一用 BTreeMap（按键排序）：
/// HashMap 每次保存键序随机——project.yaml 跨会话首存必重排（git diff 噪声）、
/// sqlite config_snapshot 不稳定、变量表/目标表 UI 显示顺序随机。
/// HashMap 仅保留给非序列化的内部传输结构（如 StepResult.output_vars）。
pub type YamlMap<V> = BTreeMap<String, V>;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Project {
    pub name: String,
    pub description: Option<String>,
    /// 归类链（项目层）："/" 分隔的层级路径（如 "yudao/后台"），对应磁盘
    /// projects/<a>/<b>/<工程>/ 的父目录链，层级深度不限。None = 平铺工程
    /// （projects/<工程>/，旧布局默认如此）。手动挪工程目录后，discover
    /// 以相对 projects 根的完整父目录链回填此字段；单段值 = 一层（兼容旧配置）。
    #[serde(default)]
    pub category: Option<String>,
    /// 本地代码目录（UI 输入框绑定）
    pub local_path: String,
    /// 环境 → 变量表
    pub variables: YamlMap<EnvironmentVariables>,
    /// 项目级工具覆盖：键相同整体覆盖全局 tools.yaml 条目。
    /// 用于 pnpm/yarn 等工程内工具链的按项目固定（§6.5），如
    /// tools: { pnpm: { command: D:/tools/pnpm/pnpm.cmd, tool_type: custom } }
    #[serde(default)]
    pub tools: YamlMap<Tool>,
    /// 关联的 job 文件名列表
    pub jobs: Vec<String>,
    /// 项目级目标定义（键 = 目标名）：不同项目的 prod 可以是不同服务器。
    /// 与全局 targets.yaml 合并时项目同名覆盖全局（§3.5）。
    #[serde(default)]
    pub targets: YamlMap<Target>,
    /// 工具版本要求（mise 风格）：键 = tools.yaml / 项目级 tools 的工具名，
    /// 值 = 要求形态（">=21" / "22" 前缀匹配 22.x / "22.1.3"）。
    /// 运行前与 tools.yaml 探测到的 version 对比，偏差零步失败；预览显示偏差。
    #[serde(default)]
    pub tools_require: YamlMap<String>,
    /// 流程分组（项目树展示用）：分组只是名字列表，流程通过自身的
    /// `group` 字段归属；引用了列表外分组名的流程会动态显示为该组。
    /// 空分组因此可以持久存在（先建组、后往里加任务）。
    #[serde(default)]
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EnvironmentVariables {
    /// v0.4 §3.1：flatten 使 YAML 中直接展开键值对（没有 vars 包装层），
    /// 与 project.yaml 的 variables: staging: {REGISTRY: ...} 结构一一对应。
    #[serde(flatten)]
    pub vars: YamlMap<String>,
}

// ---------------------------------------------------------------------------
// Job（§3.2）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Job {
    pub name: String,
    pub project: String,
    pub description: Option<String>,
    /// 默认执行目标（SSH host / k8s context 名）
    pub target: Option<String>,
    /// 默认环境（staging / prod），决定变量替换
    pub environment: Option<String>,
    /// 整个 job 超时（秒）；0 / 不填 = 不限时（步骤级 timeout: 0 同语义）
    pub timeout: Option<u64>,
    /// 人工确认门（GHA environment protection 思路）：执行前要求输入该确认词才放行，
    /// 防手滑上生产。例：confirm: prod —— 运行时弹窗输入 prod 才开始。
    pub confirm: Option<String>,
    /// 前置检查（Task preconditions 语义）：执行前在发版机本地逐条跑 check 命令，
    /// 任一退出码非 0 → 整个 job 零秒失败并展示 message（人话说明）。
    pub preconditions: Vec<Precondition>,
    /// handlers（Ansible handlers + notify）：变更才触发的收尾步骤，按定义顺序执行。
    /// 主流程步骤 `notify: [名字]` 且**实际产生了变更**（上传真的传了新内容 / 命令真的执行了，
    /// creates/when 跳过不算），job 成功结束后才执行对应 handler——
    /// 典型用法：只有真的传了新 jar，才执行远端重启。
    #[serde(default)]
    pub handlers: Vec<Step>,
    pub on_failure: FailureAction,
    /// job 级整体重试（on_failure: retry 时生效）：失败后从头重跑，
    /// 最多 max_attempts 次（含首次；未配置默认 2）。仅作用于非 continue_on_error 的步骤失败。
    #[serde(default)]
    pub retry: Option<RetryConfig>,
    pub steps: Vec<Step>,
    /// 项目级默认工作目录（相对 local_path）
    pub working_dir: Option<String>,
    /// 所属分组（project.yaml groups 列表里的名字；None = 不分组，旧配置默认如此）。
    /// 纯项目树展示用，不影响执行。
    #[serde(default)]
    pub group: Option<String>,
    /// 定时触发（GUI 内嵌调度器）：app 运行期间按 cron 到点自动启动本流程。
    /// 与 confirm 互斥——带确认门的流程禁止定时（无人值守不该绕过防手滑门）。
    #[serde(default)]
    pub schedule: Option<JobSchedule>,
}

/// 定时触发配置（GUI 内嵌调度器，cron 语义见 scheduler 模块）。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct JobSchedule {
    /// cron 表达式：5 段（分 时 日 月 周）或 @daily / @weekly / @hourly / @monthly 别名
    pub cron: String,
    /// 暂停开关：false = 保留配置但不触发（定时列表里显示「已暂停」）
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// job 前置检查条目：check 在发版本机本地执行（经变量替换），退出码 0 = 通过
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Precondition {
    /// 本地检查命令，如 java -version / test -d /opt/backup
    pub check: String,
    /// 失败时展示的人话说明（如「JDK 未安装」）；空 = 用命令输出兜底
    #[serde(default)]
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailureAction {
    /// 失败立即停止（默认）
    #[default]
    Stop,
    /// 跳过当前步骤继续
    Continue,
    /// 重试整个 job（P1）
    Retry,
}
kebab_string_enum!(FailureAction {
    Stop => "stop",
    Continue => "continue",
    Retry => "retry",
});

// ---------------------------------------------------------------------------
// Step（§3.3）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Step {
    pub name: Option<String>,
    /// 引用 tools.yaml 里的工具名
    pub tool: String,
    /// 自由输入，支持多行
    pub command: String,
    pub step_type: StepType,
    /// 手写 YAML 漏写 enabled: 时默认**启用**（GHA/Ansible 语义）——
    /// 缺省 false 会让步骤静默跳过，只能靠预览/控制台的"未启用"提示发现。
    /// Default 实现与 serde 同口径（enabled: true）
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub continue_on_error: bool,
    /// 单步超时（秒）：不填 = 全局 default_timeout（config.yaml，缺省 600）；
    /// 填 0 = 本步不限时（仍受作业级 timeout 掐顶）
    pub timeout: Option<u64>,
    pub retry: Option<RetryConfig>,
    /// 相对 project.local_path 的子目录
    pub working_dir: Option<String>,
    /// 步骤级额外环境变量
    pub env: YamlMap<String>,
    /// 凭据注入（TODO「第三方工具管理 · 方案 B」）：环境变量名 → Credential Manager 键。
    /// 运行时从凭据管理器取密码注入子进程 env——密码不进命令行、不落 YAML。
    /// 例：MYSQL_PWD → db/prod-mysql（先 `remote-build set-password db/prod-mysql <密码>` 保存）。
    /// 凭据键支持 ${{ }} 变量替换；键未存储 → 本步失败并给保存指引。
    #[serde(default)]
    pub secret_env: YamlMap<String>,
    /// 条件执行（Ansible when 语义；YAML 可写 when: 或 condition:，二者等价）。
    /// 例：${{ variables.ENV }} == prod / ${{ env.VERSION != '' }}
    #[serde(alias = "when")]
    pub condition: Option<String>,
    /// 状态守卫（Ansible creates 语义）：该路径已存在则跳过本步，重跑秒过已完成步骤。
    /// 本地步骤相对 project.local_path（支持 * 通配）；SSH 目标为远端路径（相对 = work_root）。
    /// 例：「拉依赖」creates node_modules、「编译」creates target/*.jar
    pub creates: Option<String>,
    /// step_type=k8s-apply 时有效（P1.5 生效）
    pub k8s_watch: Option<Vec<K8sWatchTarget>>,
    /// 步骤级目标（§3.3）：覆盖流程级默认目标——混合流程的关键。
    /// 例：下载/编译用 local，上传/发布用 prod。None = 跟随流程的 job.target。
    #[serde(default)]
    pub target: Option<String>,
    /// 步骤输出捕获（GHA step outputs）：步骤成功后对 stdout 全文按正则取首个匹配，
    /// 有捕获组取组 1、无捕获组取整行匹配，存为运行时变量；
    /// 后续步骤用 ${{ env.<键> }} 引用（与 .env 约定同一命名空间）。
    /// 例：outputs: { VERSION: 'VERSION=(\S+)' } ← echo VERSION=1.2.0
    #[serde(default)]
    pub outputs: YamlMap<String>,
    /// 通知的 handler 名（Ansible notify）：本步骤实际产生变更（上传了新内容 /
    /// 命令真的执行，creates / when / enabled 跳过不算）时登记，job 成功结束后
    /// 按定义顺序执行对应 handlers。例：notify: [重启服务]
    #[serde(default)]
    pub notify: Vec<String>,
    /// step_type=wait 的探测模式（None = 沿用旧行为：轮询执行 step.command）
    pub wait: Option<WaitProbe>,
}

impl Default for Step {
    fn default() -> Self {
        // 与 serde 缺字段口径一致：enabled 缺省启用（见字段注释）
        Self {
            name: None,
            tool: String::new(),
            command: String::new(),
            step_type: StepType::default(),
            enabled: true,
            continue_on_error: false,
            timeout: None,
            retry: None,
            working_dir: None,
            env: YamlMap::new(),
            secret_env: YamlMap::new(),
            condition: None,
            creates: None,
            k8s_watch: None,
            target: None,
            outputs: YamlMap::new(),
            notify: Vec::new(),
            wait: None,
        }
    }
}

/// serde 缺字段时的 enabled 值（Default 同口径）
fn default_true() -> bool {
    true
}

/// wait 步骤探测模式（Docker Compose healthcheck / Ansible wait_for 同款三模式）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaitMode {
    /// 轮询执行命令（本地或远端），退出码 0 = 就绪（原有行为）
    #[default]
    Command,
    /// 从发版机直连 tcp host:port，可连 = 就绪（部署后验证服务可达）
    Tcp,
    /// 从发版机发 HTTP GET，状态码 2xx = 就绪（仅 http://；https 请用命令模式 curl）
    Http,
}
kebab_string_enum!(WaitMode {
    Command => "command",
    Tcp => "tcp",
    Http => "http",
});

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WaitProbe {
    pub mode: WaitMode,
    /// command 模式：探测命令（空 = 沿用 step.command）；tcp 模式：host:port；http 模式：http://host[:port]/path
    #[serde(default)]
    pub target: String,
    /// 轮询间隔秒（0 = 默认 5）
    #[serde(default)]
    pub interval_seconds: u64,
    /// command 模式专属：探测命令返回该退出码 = 致命失败，立即结束步骤不再轮询
    /// （长任务 fire-and-poll 配方：远端脚本对 status=failed 以约定码退出，如 2）。
    /// None（默认）= 关闭：非 0 退出码一律视为"还没就绪"继续等待。
    #[serde(default)]
    pub fail_exit_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StepType {
    /// 执行命令，退出即走
    #[default]
    Exec,
    /// 轮询等条件满足
    Wait,
    /// 文件传输（pscp，本地 -> 远端）
    Upload,
    /// 文件下载（pscp，远端 -> 本地）：拉远端产物 / 日志回来
    Download,
    /// 打包为 zip（本地操作，供后续 upload 单文件上传，§5.8）
    Pack,
    /// kubectl apply + 自动 watch 资源状态（P1.5）
    K8sApply,
}
kebab_string_enum!(StepType {
    Exec => "exec",
    Wait => "wait",
    Upload => "upload",
    Download => "download",
    Pack => "pack",
    K8sApply => "k8s-apply",
});

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RetryConfig {
    pub max_attempts: u32,
    pub backoff_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct K8sWatchTarget {
    pub kind: String,
    pub name: String,
    pub namespace: Option<String>,
    pub min_ready: Option<u32>,
}

// ---------------------------------------------------------------------------
// Tool（§3.4）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Tool {
    pub name: String,
    pub tool_type: ToolType,
    /// 可执行文件名或完整路径
    pub command: String,
    pub version: Option<String>,
    pub version_check: Option<String>,
    /// 首次启动时从哪个环境变量探测到
    pub detected_from: Option<String>,
    /// 工具级环境变量（如 JAVA_HOME）
    pub env: YamlMap<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolType {
    /// 系统已装，PATH 里能找到
    #[default]
    System,
    /// 需要下载解压
    Archive,
    /// 自定义路径
    Custom,
    /// 一段脚本当工具
    Script,
}
kebab_string_enum!(ToolType {
    System => "system",
    Archive => "archive",
    Custom => "custom",
    Script => "script",
});

/// tools.yaml 的文件根结构
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolsFile {
    pub tools: YamlMap<Tool>,
}

// ---------------------------------------------------------------------------
// Target（§3.5）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Target {
    pub name: String,
    pub target_type: TargetType,
    /// SSH 传输实现（v0.5 §5.2 换防）：russh = 进程内默认传输；
    /// putty = 按目标兜底（需要 PuTTY 套件在位）。
    /// None（旧配置缺字段）= 兼容模式按 putty 执行，升级前行为不变。
    pub transport: Option<TransportKind>,
    /// 远端工作目录
    pub work_root: Option<String>,
    pub env: YamlMap<String>,
    /// 凭据管理器的键（运行时按作用域回填：{项目}/{目标} 或 global/{目标}），不序列化
    #[serde(skip)]
    pub cred_key: Option<String>,
}

/// SSH 传输实现（v0.5 §5.2 换防）：russh = 进程内默认传输；putty = PuTTY 套件兜底。
/// Target.transport 缺省（None）= 兼容模式按 putty（升级前行为不变），与枚举的
/// 字面量解析无关。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Russh,
    Putty,
}
kebab_string_enum!(TransportKind {
    Russh => "russh",
    Putty => "putty",
});

#[derive(Debug, Clone, PartialEq, Default)]
pub enum TargetType {
    /// YAML 双形态：
    ///   target_type: { ssh: { host: ..., port: ..., user: ..., auth: ... } }
    ///   target_type: local
    /// yaml_serde 的 derive 枚举会输出 `!ssh` tag，与文档格式不符，故手写实现。
    Ssh {
        host: String,
        port: u16,
        user: String,
        auth: AuthMethod,
        /// 主机键指纹（SHA256:...），设置后经 plink -hostkey 固定，免去首次交互确认。
        /// 首次连接测试失败时输出会带上服务器指纹，复制填入即可（TOFU）。
        host_key: Option<String>,
        /// 跳板机（SSH ProxyJump 语义）：目标不可直连时，先连跳板并在其连接上开
        /// direct-tcpip 通道隧道到目标 SSH 端口。None = 直连（旧行为，缺省兼容）。
        /// 仅 russh 传输支持；putty 目标配跳板在传输层直接报错引导切换。
        jump: Option<JumpConfig>,
    },
    Kubernetes {
        kubeconfig: String,
        context: Option<String>,
        namespace: Option<String>,
        registry: Option<String>,
    },
    /// 本机执行
    #[default]
    Local,
}

/// TargetType::Ssh 的字段载体（用于映射形式反/序列化）
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct SshTargetFields {
    host: String,
    port: u16,
    user: String,
    auth: AuthMethod,
    host_key: Option<String>,
    jump: Option<JumpConfig>,
}

impl Default for SshTargetFields {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: AuthMethod::default(),
            host_key: None,
            jump: None,
        }
    }
}

/// TargetType::Kubernetes 的字段载体
#[derive(serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct KubernetesTargetFields {
    kubeconfig: String,
    context: Option<String>,
    namespace: Option<String>,
    registry: Option<String>,
}

impl serde::Serialize for TargetType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            TargetType::Local => serializer.serialize_str("local"),
            TargetType::Ssh {
                host,
                port,
                user,
                auth,
                host_key,
                jump,
            } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(
                    "ssh",
                    &SshTargetFields {
                        host: host.clone(),
                        port: *port,
                        user: user.clone(),
                        auth: auth.clone(),
                        host_key: host_key.clone(),
                        jump: jump.clone(),
                    },
                )?;
                map.end()
            }
            TargetType::Kubernetes {
                kubeconfig,
                context,
                namespace,
                registry,
            } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(
                    "kubernetes",
                    &KubernetesTargetFields {
                        kubeconfig: kubeconfig.clone(),
                        context: context.clone(),
                        namespace: namespace.clone(),
                        registry: registry.clone(),
                    },
                )?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for TargetType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = yaml_serde::Value::deserialize(deserializer)?;
        match value {
            yaml_serde::Value::String(s) => match s.as_str() {
                "local" => Ok(TargetType::Local),
                other => Err(serde::de::Error::custom(format!(
                    "未知 target_type: {other}（期望 ssh / kubernetes / local）"
                ))),
            },
            yaml_serde::Value::Mapping(m) => {
                if m.len() != 1 {
                    return Err(serde::de::Error::custom(
                        "target_type 映射只允许一个键（ssh / kubernetes）",
                    ));
                }
                let (k, v) = m.into_iter().next().expect("len checked");
                let key = k
                    .as_str()
                    .ok_or_else(|| serde::de::Error::custom("target_type 键必须是字符串"))?;
                match key {
                    "ssh" => {
                        let f: SshTargetFields =
                            yaml_serde::from_value(v).map_err(serde::de::Error::custom)?;
                        Ok(TargetType::Ssh {
                            host: f.host,
                            port: f.port,
                            user: f.user,
                            auth: f.auth,
                            host_key: f.host_key,
                            jump: f.jump,
                        })
                    }
                    "kubernetes" => {
                        let f: KubernetesTargetFields =
                            yaml_serde::from_value(v).map_err(serde::de::Error::custom)?;
                        Ok(TargetType::Kubernetes {
                            kubeconfig: f.kubeconfig,
                            context: f.context,
                            namespace: f.namespace,
                            registry: f.registry,
                        })
                    }
                    other => Err(serde::de::Error::custom(format!(
                        "未知 target_type: {other}（期望 ssh / kubernetes / local）"
                    ))),
                }
            }
            _ => Err(serde::de::Error::custom(
                "target_type 必须是字符串（local）或单键映射（ssh / kubernetes）",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum AuthMethod {
    // YAML 双形态：auth: { key: { path: ... } } 或 auth: agent / none
    Key {
        path: String,
    },
    Password {
        encrypted: String,
    },
    /// pageant / ssh-agent
    Agent,
    #[default]
    None,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct KeyAuthFields {
    path: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PasswordAuthFields {
    encrypted: String,
}

impl serde::Serialize for AuthMethod {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            AuthMethod::Agent => serializer.serialize_str("agent"),
            AuthMethod::None => serializer.serialize_str("none"),
            AuthMethod::Key { path } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("key", &KeyAuthFields { path: path.clone() })?;
                map.end()
            }
            AuthMethod::Password { encrypted } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(
                    "password",
                    &PasswordAuthFields {
                        encrypted: encrypted.clone(),
                    },
                )?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for AuthMethod {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = yaml_serde::Value::deserialize(deserializer)?;
        match value {
            yaml_serde::Value::Null => Ok(AuthMethod::None),
            yaml_serde::Value::String(s) => match s.as_str() {
                // password 简写合法：密码值存 Credential Manager（按目标名），YAML 里不带值
                "agent" => Ok(AuthMethod::Agent),
                "none" => Ok(AuthMethod::None),
                "password" => Ok(AuthMethod::Password {
                    encrypted: String::new(),
                }),
                other => Err(serde::de::Error::custom(format!(
                    "未知 auth: {other}（期望 key / password / agent / none）"
                ))),
            },
            yaml_serde::Value::Mapping(m) => {
                if m.len() != 1 {
                    return Err(serde::de::Error::custom(
                        "auth 映射只允许一个键（key / password）",
                    ));
                }
                let (k, v) = m.into_iter().next().expect("len checked");
                let key = k
                    .as_str()
                    .ok_or_else(|| serde::de::Error::custom("auth 键必须是字符串"))?;
                match key {
                    "key" => {
                        let f: KeyAuthFields =
                            yaml_serde::from_value(v).map_err(serde::de::Error::custom)?;
                        Ok(AuthMethod::Key { path: f.path })
                    }
                    "password" => {
                        let f: PasswordAuthFields =
                            yaml_serde::from_value(v).map_err(serde::de::Error::custom)?;
                        Ok(AuthMethod::Password {
                            encrypted: f.encrypted,
                        })
                    }
                    other => Err(serde::de::Error::custom(format!(
                        "未知 auth: {other}（期望 key / password / agent / none）"
                    ))),
                }
            }
            _ => Err(serde::de::Error::custom(
                "auth 必须是字符串（agent / none）或单键映射（key / password）",
            )),
        }
    }
}

/// 跳板机配置（TargetType::Ssh.jump）：目标不可直连（如 KVM 宿主机里的 NAT 虚拟机）时，
/// 经由可达的宿主机建立 SSH 隧道再连目标（SSH ProxyJump 语义，单级）。
/// 字段语义与 TargetType::Ssh 同名字段一致；host 是「跳板上可见的目标地址」，
/// 密码存凭据管理器，键为目标的凭据键加 /jump 后缀（如 {项目}/{目标}/jump）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct JumpConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: AuthMethod,
    /// 跳板机自己的主机键指纹（TOFU），与目标指纹互相独立
    pub host_key: Option<String>,
}

impl Default for JumpConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: AuthMethod::default(),
            host_key: None,
        }
    }
}

// ---------------------------------------------------------------------------
// 全局配置（§3.6）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalConfig {
    /// 步骤默认超时（秒）：步骤未显式配 step.timeout 时的兜底（引擎接线）；
    /// 0 = 未配置步骤不限时
    pub default_timeout: u64,
    /// 日志与运行历史的保留天数（SQLite runs 按 started_at 清理）
    pub log_retention_days: u32,
    /// 是否保留运行历史（SQLite ~/.remote-build/data/history.db；关掉则完全不建库）
    pub save_history: bool,
    /// 作业结束时弹 Windows 桌面通知（toast，最小化时也能看到结果）
    pub desktop_notify: bool,
    /// 项目配置扫描根（discover 只认 <root>/<项目>/project.yaml）。
    /// 旧名 workspace_root 与代码工作区 workspace/（git 克隆落点）撞名易误解，
    /// 改名 projects_root；alias 兼容读旧 config.yaml
    #[serde(alias = "workspace_root")]
    pub projects_root: String,
    pub theme: Theme,
    /// PuTTY 配置
    pub putty: PuttyConfig,
    /// 消息通知（Mattermost / 钉钉 / 邮箱）：作业结束时按渠道推送。
    /// 凭据（webhook URL、钉钉 token/secret、SMTP 密码）一律存凭据管理器，不落 YAML
    #[serde(skip_serializing_if = "NotifyConfig::is_default")]
    pub notify: NotifyConfig,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            default_timeout: 600,
            log_retention_days: 30,
            save_history: true,
            desktop_notify: true,
            projects_root: String::new(), // 由 config::default_global() 填充实际路径
            theme: Theme::Dark,
            putty: PuttyConfig { custom_path: None },
            notify: NotifyConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PuttyConfig {
    /// 自定义 PuTTY 目录（需含 plink.exe / pscp.exe）；
    /// 未设置时探测系统 PATH → Program Files（内置捆绑目录 2026-10-28 移除）
    pub custom_path: Option<String>,
}

// ---------------------------------------------------------------------------
// 消息通知（Mattermost / 钉钉 / 邮箱）
// ---------------------------------------------------------------------------

/// 通知总配置：触发时机 + 各渠道开关。
/// 全部字段 serde default——旧 config.yaml（无 notify 键）照常解析；
/// 未启用任何渠道时序列化回 YAML 也整块省略，不污染手写配置。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct NotifyConfig {
    /// 作业失败时推送（默认开：失败通知是本功能的最初动机）
    pub on_failure: bool,
    /// 作业成功时推送（默认关：成功刷屏，失败才值得打扰）
    pub on_success: bool,
    /// Mattermost incoming webhook
    pub mattermost: MattermostNotify,
    /// 钉钉自定义机器人
    pub dingtalk: DingTalkNotify,
    /// 邮箱（SMTP 直发）
    pub email: EmailNotify,
}

impl NotifyConfig {
    /// 未启用任何渠道 = 全默认，序列化时整块省略（serde skip_serializing_if）
    pub fn is_default(&self) -> bool {
        *self == NotifyConfig::default()
    }
}

/// Mattermost：webhook URL 是 bearer 凭据，存凭据管理器（键 notify:mattermost），
/// YAML 只留开关
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MattermostNotify {
    pub enabled: bool,
}

/// 钉钉：access_token 与加签 secret 均为凭据，存凭据管理器
/// （键 notify:dingtalk-token / notify:dingtalk-secret）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct DingTalkNotify {
    pub enabled: bool,
}

/// 邮箱：服务器参数非敏感，落 YAML；密码存凭据管理器（键 notify:smtp-password）。
/// ssl: starttls（587 常规）/ ssl（465 隐式 TLS）/ none（25 明文，内网中继）
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct EmailNotify {
    pub enabled: bool,
    #[serde(default)]
    pub smtp_host: String,
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    /// starttls / ssl / none（kebab）
    #[serde(default = "default_smtp_ssl")]
    pub ssl: String,
    /// SMTP 认证用户名（一般即邮箱地址）；空 = 匿名（内网中继）
    #[serde(default)]
    pub username: String,
    /// 发件人（缺省用 username）
    #[serde(default)]
    pub from: String,
    /// 收件人列表
    #[serde(default)]
    pub to: Vec<String>,
}

fn default_smtp_port() -> u16 {
    587
}

fn default_smtp_ssl() -> String {
    "starttls".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    Light,
    #[default]
    Dark,
    System,
}
kebab_string_enum!(Theme {
    Light => "light",
    Dark => "dark",
    System => "system",
});

// ---------------------------------------------------------------------------
// 变量文件（§3.7）：全局 variables.yaml 兜底方案已废弃（曾有的 VariablesFile
// 结构零引用已删）——变量组只存在于 project.yaml 的 variables: 段
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 日志事件与状态（§4.2 / §4.4）——仅进程内 mpsc 传输，不序列化到 YAML
// ---------------------------------------------------------------------------

/// §4.2 事件协议，字段按设计文档完整定义；P0 UI 未消费的 step_index / run_id
/// 供 P1 控制台按步骤过滤、历史检索使用
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum LogEvent {
    /// skipped = 跳过（未启用 / condition 不满足）：引擎随后仍补一条 StepEnd(0)，
    /// UI 据此显示灰色"跳过"而非绿色"成功"
    StepStart {
        step_index: usize,
        name: String,
        skipped: bool,
    },
    Stdout {
        step_index: usize,
        line: String,
    },
    Stderr {
        step_index: usize,
        line: String,
    },
    StepEnd {
        step_index: usize,
        exit_code: i32,
        duration_ms: u64,
    },
    /// 失败重试的退避等待开始（UI 显示黄色等待态；退避结束引擎补一条 StepStart 表示恢复执行）
    StepRetryWait {
        step_index: usize,
        attempt: u32,
    },
    JobEnd {
        run_id: String,
        status: JobStatus,
        total_duration_ms: u64,
    },
    Error {
        message: String,
    },
    /// 组运行（第五批）：组内一个流程开始——UI 自动切到该流程并复位步骤可视化。
    /// 整个组结束才发 JobEnd（聚合状态），单流程结束只发 GroupJobEnd。
    GroupJobBegin {
        run_id: String,
        group: String,
        project: String,
        job: String,
        index: usize,
        total: usize,
    },
    /// 组运行：组内一个流程结束（UI 更新汇总与续跑指针，不置 run.finished）
    GroupJobEnd {
        run_id: String,
        group: String,
        project: String,
        job: String,
        index: usize,
        total: usize,
        status: JobStatus,
        duration_ms: u64,
    },
}

/// 落 SQLite 时用 `.short()` 转字符串：running / success / failed / cancelled / timeout。
/// 仅内部传输，不做 serde（serde_yaml 会输出 tag 形式，与字符串语义不符）。
#[derive(Debug, Clone)]
pub enum JobStatus {
    /// 运行中：P0 用 RunHandle.finished == None 表达，落 SQLite（P1）时用本变体
    #[allow(dead_code)]
    Running,
    Success,
    /// 成功但有 continue_on_error / on_failure=continue 的步骤失败被跳过
    /// （GHA 黄灯语义：结论成功，汇总里标注哪些步骤失败过）
    SucceededWithFailures {
        failed_steps: Vec<usize>,
    },
    Failed {
        step_index: usize,
        reason: String,
    },
    Cancelled,
    Timeout,
}

impl JobStatus {
    /// 前置检查失败的 step_index 占位（不对应任何真实步骤）
    pub const PRECONDITION_STEP: usize = usize::MAX;
    /// handler 失败的 step_index 占位：handlers 不在主流程步骤序列里，
    /// 报 handler_base+hi 会给出一个不存在的"Step N"；失败原因自带 handler 名
    pub const HANDLER_STEP: usize = usize::MAX - 1;

    pub fn short(&self) -> String {
        match self {
            JobStatus::Running => "running".into(),
            JobStatus::Success => "success".into(),
            JobStatus::SucceededWithFailures { failed_steps } => {
                let list = failed_steps
                    .iter()
                    .map(|i| (i + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                format!("success（{list} 步失败被跳过）")
            }
            JobStatus::Failed { step_index, reason } => {
                if *step_index == Self::PRECONDITION_STEP {
                    format!("failed (precondition: {reason})")
                } else if *step_index == Self::HANDLER_STEP {
                    // reason 已含 handler 名，不再拼步骤号
                    format!("failed ({reason})")
                } else {
                    // 对外展示统一 1 起始（与 StepStart/StepEnd 事件一致）
                    format!("failed (step {}: {})", step_index + 1, reason)
                }
            }
            JobStatus::Cancelled => "cancelled".into(),
            JobStatus::Timeout => "timeout".into(),
        }
    }

    pub fn ok(&self) -> bool {
        matches!(
            self,
            JobStatus::Success | JobStatus::SucceededWithFailures { .. }
        )
    }
}

#[derive(Debug)]
pub enum StepResult {
    Success {
        exit_code: i32,
        duration_ms: u64,
        /// 步骤产出变量，合并进 ctx.variables
        output_vars: HashMap<String, String>,
        /// 本步骤是否实际产生变更（上传真传了 / 命令真执行了；creates/when 跳过 = false）
        /// —— step.notify 的登记依据
        changed: bool,
    },
    Failed {
        exit_code: i32,
        duration_ms: u64,
        reason: String,
    },
    Cancelled,
    Timeout,
}

// ---------------------------------------------------------------------------
// 项目校验（§9.4）
// ---------------------------------------------------------------------------

/// 项目校验问题（仅 UI 提示用，不序列化到 YAML）
/// field 标识出问题的配置项；规则现覆盖 local_path 与 category（归类一致性）
#[derive(Debug, Clone)]
pub enum ValidationIssue {
    /// 阻断性问题：目录缺失、配置不完整，Run 前必须解决
    Error {
        /// 预留：扩展规则后按字段定位（当前 UI 只展示 message）
        #[allow(dead_code)]
        field: String,
        message: String,
    },
    /// 非阻断提醒：如目录存在但不是 git 仓库
    Warning { field: String, message: String },
}

// ---------------------------------------------------------------------------
// 测试：YAML ↔ 结构体 序列化对齐（v0.4 评审修复的回归测试）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_yaml_direct_key_values() {
        // §3.1 示例：variables 下直接展开键值对，没有 vars 包装层
        let yaml = r#"
name: payment-service
description: "支付核心服务"
local_path: D:\workspace\payment-service
variables:
  staging:
    REGISTRY: registry-staging.internal:5000
    NAMESPACE: staging
  prod:
    REGISTRY: registry-prod.internal:5000
    NAMESPACE: production
jobs:
  - build
  - deploy-prod
targets:
  build-server-01:
    target_type:
      ssh:
        host: 10.0.0.5
        port: 22
        user: builder
        auth: password
env_file: null
"#;
        let p: Project = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(p.name, "payment-service");
        assert_eq!(
            p.variables["staging"].vars["REGISTRY"],
            "registry-staging.internal:5000"
        );
        assert_eq!(p.variables["prod"].vars["NAMESPACE"], "production");

        // 反序列化后再序列化仍是无 vars 包装层的形态
        let out = yaml_serde::to_string(&p).unwrap();
        assert!(!out.contains("vars:"), "flatten 后不应出现 vars: 包装层");
    }

    #[test]
    fn step_type_kebab_case() {
        // K8sApply ↔ k8s-apply（v0.4 §3.3）
        let s: StepType = yaml_serde::from_str("k8s-apply").unwrap();
        assert!(matches!(s, StepType::K8sApply));
        assert_eq!(yaml_serde::to_string(&s).unwrap().trim(), "k8s-apply");

        for (raw, expected) in [
            ("exec", StepType::Exec),
            ("wait", StepType::Wait),
            ("upload", StepType::Upload),
        ] {
            let s: StepType = yaml_serde::from_str(raw).unwrap();
            assert!(std::mem::discriminant(&s) == std::mem::discriminant(&expected));
        }

        // 嵌在 struct 里序列化必须是纯字符串（serde_yaml derive 会变成 !exec tag）
        #[derive(serde::Serialize)]
        struct Wrap {
            step_type: StepType,
        }
        let yaml = yaml_serde::to_string(&Wrap {
            step_type: StepType::Exec,
        })
        .unwrap();
        assert_eq!(yaml.trim(), "step_type: exec");
    }

    #[test]
    fn failure_action_kebab_case() {
        let f: FailureAction = yaml_serde::from_str("stop").unwrap();
        assert!(matches!(f, FailureAction::Stop));
        let f: FailureAction = yaml_serde::from_str("continue").unwrap();
        assert!(matches!(f, FailureAction::Continue));
        assert_eq!(
            yaml_serde::to_string(&FailureAction::Retry).unwrap().trim(),
            "retry"
        );

        // 未知值给出可读错误
        let err = yaml_serde::from_str::<FailureAction>("halt").unwrap_err();
        assert!(err.to_string().contains("halt"));
    }

    #[test]
    fn job_yaml_parses() {
        // §3.2 示例
        let yaml = r#"
name: build
project: payment-service
description: "Maven 编译打包"
target: build-server-01
environment: staging
timeout: 600
on_failure: stop
working_dir: null
steps:
  - name: "mvn clean package"
    tool: maven
    command: mvn clean package -DskipTests
    step_type: exec
    enabled: true
"#;
        let j: Job = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(j.steps.len(), 1);
        assert!(matches!(j.steps[0].step_type, StepType::Exec));
        assert!(j.steps[0].enabled);
        assert!(matches!(j.on_failure, FailureAction::Stop));
    }

    #[test]
    fn step_when_alias_and_creates() {
        // when: 是 condition 的别名（Ansible 风格写法）；creates 状态守卫
        let yaml = r#"
name: w
project: p
steps:
  - name: 拉依赖
    command: pnpm install
    step_type: exec
    enabled: true
    when: ${{ variables.ENV }} == prod
    creates: node_modules
"#;
        let j: Job = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(
            j.steps[0].condition.as_deref(),
            Some("${{ variables.ENV }} == prod")
        );
        assert_eq!(j.steps[0].creates.as_deref(), Some("node_modules"));
    }

    #[test]
    fn new_step_fields_roundtrip() {
        // v0.5 新字段：outputs / notify / wait 探测 / job.handlers——旧 YAML（缺字段）仍可解析
        let yaml = r#"
name: n
project: p
handlers:
  - name: 重启服务
    command: systemctl restart app
    step_type: exec
    enabled: true
steps:
  - name: 构建
    command: pnpm build
    step_type: exec
    enabled: true
    notify:
      - 重启服务
    outputs:
      VER: 'VERSION=(\S+)'
  - name: 等服务起来
    command: ""
    step_type: wait
    enabled: true
    wait:
      mode: http
      target: http://10.0.0.5:8080/health
      interval_seconds: 3
"#;
        let j: Job = yaml_serde::from_str(yaml).unwrap();
        assert_eq!(j.handlers.len(), 1);
        assert_eq!(j.handlers[0].name.as_deref(), Some("重启服务"));
        assert_eq!(j.steps[0].notify, vec!["重启服务".to_string()]);
        assert_eq!(
            j.steps[0].outputs.get("VER").map(String::as_str),
            Some(r"VERSION=(\S+)")
        );
        let probe = j.steps[1].wait.as_ref().expect("wait probe");
        assert!(matches!(probe.mode, crate::models::WaitMode::Http));
        assert_eq!(probe.target, "http://10.0.0.5:8080/health");
        assert_eq!(probe.interval_seconds, 3);

        // 旧流程（无新字段）→ 全部默认
        let old: Job =
            yaml_serde::from_str("name: o\nproject: p\nsteps:\n  - command: echo hi\n").unwrap();
        assert!(old.steps[0].outputs.is_empty());
        assert!(old.steps[0].notify.is_empty());
        assert!(old.steps[0].wait.is_none());
        assert!(old.handlers.is_empty());
        assert!(old.schedule.is_none(), "无 schedule 字段的旧 YAML 应默认 None");
    }

    #[test]
    fn schedule_field_roundtrip() {
        // schedule（定时触发）：配置往返保真 + enabled 缺省 true + 旧 YAML 兼容
        let yaml = r#"
name: nightly-check
project: p
steps:
  - command: echo hi
schedule:
  cron: "0 3 * * *"
"#;
        let j: Job = yaml_serde::from_str(yaml).unwrap();
        let s = j.schedule.as_ref().expect("schedule 应解析出来");
        assert_eq!(s.cron, "0 3 * * *");
        assert!(s.enabled, "enabled 缺省 = true");

        // 显式暂停 + @别名 往返
        let paused: Job = yaml_serde::from_str(
            "name: n\nproject: p\nsteps: []\nschedule:\n  cron: '@weekly'\n  enabled: false\n",
        )
        .unwrap();
        let ps = paused.schedule.as_ref().unwrap();
        assert_eq!(ps.cron, "@weekly");
        assert!(!ps.enabled);

        // 往返序列化：字段名/结构稳定（YAML 保存后再读一致）
        let back: Job =
            yaml_serde::from_str(&yaml_serde::to_string(&j).unwrap()).unwrap();
        assert_eq!(back.schedule, j.schedule);
    }

    #[test]
    fn target_yaml_all_variants() {
        // §3.5 示例（v0.4 调整：目标定义内嵌 project.yaml，不再有全局 targets.yaml）：
        // project.yaml 的 targets 表 —— ssh / kubernetes / local 三种形态
        let yaml = r#"
name: demo
local_path: D:\ws\demo
targets:
  build-server-01:
    name: build-server-01
    target_type:
      ssh:
        host: 192.168.1.100
        port: 22
        user: builder
        auth:
          key:
            path: C:\Users\dev\.ssh\id_ed25519
    work_root: /opt/builds
    env: {}

  staging-k8s:
    name: staging-k8s
    target_type:
      kubernetes:
        kubeconfig: C:\Users\dev\.kube\config
        context: staging
        namespace: staging
        registry: registry-staging.internal:5000

  local:
    name: local
    target_type: local
"#;
        let p: Project = yaml_serde::from_str(yaml).unwrap();
        let targets = &p.targets;
        let ssh = &targets["build-server-01"];
        match &ssh.target_type {
            TargetType::Ssh {
                host,
                port,
                user,
                auth,
                ..
            } => {
                assert_eq!(host, "192.168.1.100");
                assert_eq!(*port, 22);
                assert_eq!(user, "builder");
                match auth {
                    AuthMethod::Key { path } => {
                        assert!(path.ends_with("id_ed25519"));
                    }
                    other => panic!("expect key auth, got {other:?}"),
                }
            }
            other => panic!("expect ssh, got {other:?}"),
        }
        assert!(matches!(
            targets["staging-k8s"].target_type,
            TargetType::Kubernetes { .. }
        ));
        assert!(matches!(targets["local"].target_type, TargetType::Local));

        // unit variant 序列化为字符串 local
        let s = yaml_serde::to_string(&TargetType::Local).unwrap();
        assert_eq!(s.trim(), "local");

        // ssh 变体序列化回映射形态（无 YAML tag）
        let yaml = yaml_serde::to_string(&ssh.target_type).unwrap();
        assert!(yaml.contains("ssh:"), "应序列化为 ssh 键映射，实际: {yaml}");
        assert!(!yaml.contains('!'), "不应出现 YAML tag，实际: {yaml}");
    }

    #[test]
    fn target_jump_config_roundtrip() {
        // 跳板机（jump）：带 jump / 缺 jump / jump 缺省字段 三种形态
        let yaml = r#"
name: demo
local_path: D:\ws\demo
targets:
  vm-1:
    name: vm-1
    target_type:
      ssh:
        host: 192.168.122.10
        user: root
        auth: password
        jump:
          host: 10.0.0.5
          port: 2222
          user: ops
          auth:
            key:
              path: C:\keys\id_ed25519
          host_key: SHA256:AbCdEf0

  vm-legacy:
    name: vm-legacy
    target_type:
      ssh:
        host: 192.168.122.11
        user: root
        auth: password

  vm-min-jump:
    name: vm-min-jump
    target_type:
      ssh:
        host: 192.168.122.12
        user: root
        auth: password
        jump:
          host: 10.0.0.5
"#;
        let p: Project = yaml_serde::from_str(yaml).unwrap();

        // 完整 jump 往返
        let TargetType::Ssh { jump, .. } = &p.targets["vm-1"].target_type else {
            panic!("vm-1 应为 ssh 目标");
        };
        let jump = jump.as_ref().expect("vm-1 应带 jump 配置");
        assert_eq!(jump.host, "10.0.0.5");
        assert_eq!(jump.port, 2222);
        assert_eq!(jump.user, "ops");
        assert!(matches!(jump.auth, AuthMethod::Key { .. }));
        assert_eq!(jump.host_key.as_deref(), Some("SHA256:AbCdEf0"));

        // 旧配置（无 jump 键）= None，兼容不变
        let TargetType::Ssh { jump, .. } = &p.targets["vm-legacy"].target_type else {
            panic!("vm-legacy 应为 ssh 目标");
        };
        assert!(jump.is_none(), "缺 jump 键应为 None");

        // jump 缺省字段：port 缺省 22，host_key/user 缺省
        let TargetType::Ssh { jump, .. } = &p.targets["vm-min-jump"].target_type else {
            panic!("vm-min-jump 应为 ssh 目标");
        };
        let jump = jump.as_ref().expect("vm-min-jump 应带 jump 配置");
        assert_eq!(jump.port, 22, "jump.port 缺省 = 22");
        assert_eq!(jump.user, "");
        assert_eq!(jump.host_key, None);

        // 往返序列化：带 jump 的目标保存后再读一致
        let back: Project = yaml_serde::from_str(&yaml_serde::to_string(&p).unwrap()).unwrap();
        assert_eq!(
            back.targets["vm-1"].target_type,
            p.targets["vm-1"].target_type
        );
    }

    #[test]
    fn global_config_defaults_and_roundtrip() {
        let yaml = "theme: dark";
        let g: GlobalConfig = yaml_serde::from_str(yaml).unwrap();
        assert!(matches!(g.theme, Theme::Dark));

        // 缺字段时用 Default
        let g: GlobalConfig = yaml_serde::from_str("{}").unwrap();
        assert_eq!(g.log_retention_days, 30);
        // 旧版 config.yaml 的已删除字段（max_concurrent_jobs / auto_update_tools /
        // putty.use_builtin——内置捆绑目录 2026-10-28 移除）应被忽略
        let old: GlobalConfig = yaml_serde::from_str(
            "max_concurrent_jobs: 3\nauto_update_tools: false\nputty:\n  use_builtin: true",
        )
        .unwrap();
        assert_eq!(old.default_timeout, 600);
        assert_eq!(old.putty.custom_path, None);
    }

    #[test]
    fn notify_config_compat_and_roundtrip() {
        // 旧 config.yaml（无 notify 键）照常解析，取全默认（全关）
        let old: GlobalConfig = yaml_serde::from_str("theme: light").unwrap();
        assert_eq!(old.notify, NotifyConfig::default());
        assert!(!old.notify.on_failure);
        assert!(!old.notify.mattermost.enabled);

        // 新字段 roundtrip；未启用任何渠道时序列化整块省略（不污染手写配置）
        let mut g = GlobalConfig::default();
        g.notify.on_failure = true;
        g.notify.email = EmailNotify {
            enabled: true,
            smtp_host: "smtp.corp.local".into(),
            smtp_port: 465,
            ssl: "ssl".into(),
            username: "rbs@corp.local".into(),
            from: String::new(),
            to: vec!["ops@corp.local".into(), "dev@corp.local".into()],
        };
        let yaml = yaml_serde::to_string(&g).unwrap();
        assert!(yaml.contains("notify:"), "有配置应序列化 notify 块: {yaml}");
        assert!(yaml.contains("smtp.corp.local"));
        assert!(
            yaml.contains("starttls") || yaml.contains("ssl"),
            "ssl 模式应落盘: {yaml}"
        );
        let back: GlobalConfig = yaml_serde::from_str(&yaml).unwrap();
        assert_eq!(back.notify, g.notify);
        assert_eq!(back.notify.email.to.len(), 2);

        let bare = yaml_serde::to_string(&GlobalConfig::default()).unwrap();
        // 注意 desktop_notify 含 "notify" 子串，须按行首键名判断
        assert!(
            !bare.lines().any(|l| l.starts_with("notify")),
            "全默认应整块省略 notify: {bare}"
        );
    }

    #[test]
    fn status_kebab_strings_for_sqlite() {
        assert_eq!(JobStatus::Cancelled.short(), "cancelled");
        assert_eq!(JobStatus::Timeout.short(), "timeout");
        assert!(JobStatus::Success.short().starts_with("success"));
    }

    /// 手写 YAML 漏写 enabled: → 默认启用（GHA/Ansible 语义）；显式 false 照旧禁用
    #[test]
    fn step_enabled_defaults_to_true_when_missing() {
        let step: Step = yaml_serde::from_str("command: echo x").unwrap();
        assert!(step.enabled, "漏写 enabled 应默认启用（此前缺省 false 静默跳过）");
        let step: Step = yaml_serde::from_str("command: echo x\nenabled: false").unwrap();
        assert!(!step.enabled, "显式 false 必须保留");
    }

    /// yaml 可见 map 字段按键排序输出：跨会话保存的 project.yaml 不再随机重排
    #[test]
    fn yaml_map_fields_serialize_sorted() {
        let mut p = Project::default();
        p.variables.insert(
            "prod".to_string(),
            EnvironmentVariables {
                vars: [("B".to_string(), "2".to_string()), ("A".to_string(), "1".to_string())]
                    .into_iter()
                    .collect(),
            },
        );
        let text = yaml_serde::to_string(&p).unwrap();
        let a = text.find("A:").expect("A 键应序列化");
        let b = text.find("B:").expect("B 键应序列化");
        assert!(a < b, "BTreeMap 字段应按键排序输出: {text}");
    }

    /// handler 失败的 step_index 哨兵：short() 不再编造不存在的"Step N"
    #[test]
    fn handler_failure_reports_handler_not_step_number() {
        let st = JobStatus::Failed {
            step_index: JobStatus::HANDLER_STEP,
            reason: "handler「重启服务」失败: 退出码 1".to_string(),
        };
        assert_eq!(st.short(), "failed (handler「重启服务」失败: 退出码 1)");
    }
}
