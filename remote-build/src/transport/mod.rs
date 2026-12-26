//! 传输抽象（设计文档 §5.1）。
//!
//! v0.5 换防（§5.2）：默认传输 = RusshTransport（进程内，免装 PuTTY）；
//! PuttyTransport 转为按目标兜底（`transport: putty` 或旧配置缺省）；
//! 本机执行走 LocalTransport。OpenSshTransport 已移除（硬化参数语义移植进 russh）。

pub mod local;
pub mod putty;
pub mod russh;
pub mod win_job;

use crate::models::{LogEvent, Target, TargetType, TransportKind};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use tokio::sync::{broadcast, mpsc};

/// 日志行流向（§5.1 v0.4 补充定义）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// 取消信号错误：引擎据此把步骤结果归为 Cancelled 而非 Failed。
/// 类型化判定（downcast）取代此前的魔法字符串比较——改提示文案不会再破坏取消路径。
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "已取消")
    }
}
impl std::error::Error for Cancelled {}

pub fn is_cancelled(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Cancelled>().is_some()
}

/// LogSink 的 mpsc 实现：把每行输出包装成 LogEvent 推给引擎/UI。
/// UI 侧在 RunHandle 里持有 receiver 逐帧消费。
/// 可选附带 stdout 捕获缓冲（step outputs：正则从全文捕获运行时变量）。
#[derive(Clone)]
pub struct LogHandle {
    pub tx: mpsc::Sender<LogEvent>,
    pub step_index: usize,
    /// stdout 全文缓冲（None = 不捕获）
    capture: Option<std::sync::Arc<std::sync::Mutex<String>>>,
    /// 通道满时被丢弃的行数（步骤收尾 report_dropped 上报一次，可诊断输出洪峰）
    dropped: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl LogHandle {
    pub fn new(tx: mpsc::Sender<LogEvent>, step_index: usize) -> Self {
        Self { tx, step_index, capture: None, dropped: Default::default() }
    }

    /// 附带 stdout 捕获缓冲的构造（step.outputs 非空时由引擎创建）
    pub fn with_capture(
        tx: mpsc::Sender<LogEvent>,
        step_index: usize,
        capture: std::sync::Arc<std::sync::Mutex<String>>,
    ) -> Self {
        Self { tx, step_index, capture: Some(capture), dropped: Default::default() }
    }

    pub fn line(&self, stream: Stream, text: impl Into<String>) {
        let line_text = text.into();
        // stdout 捕获（step outputs）：先入缓冲再发事件，缓冲满/锁失败不影响主流程。
        // 上限截断（outputs 只取首个匹配，尾部无用）——海量输出的构建日志
        // 不再无界吃内存
        if matches!(stream, Stream::Stdout) {
            if let Some(buf) = &self.capture {
                if let Ok(mut b) = buf.lock() {
                    if b.len() < CAPTURE_MAX_BYTES {
                        b.push_str(&line_text);
                        b.push('\n');
                        // 上限是"缓冲总量"而非"单行前检查"：一条超长行仍可能突破——
                        // 按字符边界截断（outputs 正则对 &str 扫描，不能出现坏字节）
                        if b.len() > CAPTURE_MAX_BYTES {
                            let mut cut = CAPTURE_MAX_BYTES;
                            while !b.is_char_boundary(cut) {
                                cut -= 1;
                            }
                            b.truncate(cut);
                        }
                    }
                }
            }
        }
        let ev = match stream {
            Stream::Stdout => LogEvent::Stdout {
                step_index: self.step_index,
                line: line_text,
            },
            Stream::Stderr => LogEvent::Stderr {
                step_index: self.step_index,
                line: line_text,
            },
        };
        // 通道满时丢弃最不关键的输出行，绝不阻塞执行
        if self.tx.try_send(ev).is_err() {
            self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// 上报并清零累计丢行数（步骤收尾调用）。上报行本身也可能撞上满通道——
    /// 那样计数滚回，下轮再报，不会丢统计。
    pub fn report_dropped(&self) {
        let n = self.dropped.swap(0, std::sync::atomic::Ordering::Relaxed);
        if n == 0 {
            return;
        }
        let ev = LogEvent::Stderr {
            step_index: self.step_index,
            line: format!("⚠ 输出过快，{n} 行日志被丢弃（完整输出见构建工具自身日志）"),
        };
        if self.tx.try_send(ev).is_err() {
            self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

// ---------------------------------------------------------------------------
// 输出行缓冲：按字节累积、遇 \n 才整体解码（russh exec 与 local 子进程共用）
// ---------------------------------------------------------------------------

/// 单行缓冲上限：无换行的超长输出流（如误 cat 二进制 / base64）不再无界吃内存，
/// 超限丢弃行首并打一条提示。正常日志行远达不到此量级
const MAX_PENDING_LINE_BYTES: usize = 8 * 1024 * 1024;

/// exec 输出按行切分缓冲：按**字节**累积，遇 \n 才整体解码。
/// SSH Data 块与 OS 管道都在任意字节边界切分——逐 chunk 解码时，跨块的多字节
/// UTF-8（中文日志）解码失败会落进 OEM 代码页兜底变成乱码且无法恢复；
/// 0x0A 不会出现在 UTF-8 多字节序列内部，行边界解码无此问题。
#[derive(Default)]
pub(crate) struct LineBuffer {
    pending: Vec<u8>,
}

impl LineBuffer {
    /// 喂入原始字节；完整行（含尾部 \n）解码后交给 sink（行尾 \r\n 已修剪）
    pub(crate) fn pump(&mut self, chunk: &[u8], mut sink: impl FnMut(String)) {
        self.pending.extend_from_slice(chunk);
        if self.pending.len() > MAX_PENDING_LINE_BYTES {
            let overflow = self.pending.len() - MAX_PENDING_LINE_BYTES;
            self.pending.drain(..overflow);
            sink(format!(
                "[line-buffer] 单行输出超过 {} MB（无换行的超长输出流？），已丢弃行首部分",
                MAX_PENDING_LINE_BYTES / (1024 * 1024)
            ));
        }
        while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            sink(decode_line(&line));
        }
    }

    /// 流结束后冲出未以 \n 结尾的残余行
    pub(crate) fn flush(&mut self, mut sink: impl FnMut(String)) {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            sink(decode_line(&rest));
        }
    }
}

fn decode_line(bytes: &[u8]) -> String {
    decode_console_bytes(bytes)
        .trim_end_matches(['\r', '\n'])
        .to_string()
}

/// 进程退出状态（§5.6）。与 std::process::ExitStatus 区分，统一跨本地/远端语义。
#[derive(Debug, Clone, Copy)]
pub struct ExitStatus {
    pub code: i32,
    pub success: bool,
}

impl ExitStatus {
    pub fn from_code(code: i32) -> Self {
        Self { code, success: code == 0 }
    }
}

#[async_trait]
pub trait RemoteTransport: Send + Sync {
    /// 执行一条命令；取消信号到达时 kill 子进程并返回 Cancelled 错误
    async fn exec(
        &self,
        target: &Target,
        command: &str,
        working_dir: &str,
        env: &BTreeMap<String, String>,
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<ExitStatus>;

    async fn upload(
        &self,
        target: &Target,
        local: &std::path::Path,
        remote: &str,
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<()>;

    /// 批量上传（一个 upload 步骤的多条映射）：默认逐条走 [`Self::upload`]
    /// （putty 路径行为不变）；russh 覆写为单连接单 SFTP 会话——N 个映射只付
    /// 1 次握手。此前逐条新建连接，多 jar 场景 N+2 次握手是主要耗时
    async fn upload_many(
        &self,
        target: &Target,
        items: &[(std::path::PathBuf, String)],
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<()> {
        for (local, remote) in items {
            self.upload(target, local, remote, log, cancel).await?;
        }
        Ok(())
    }

    /// download 步骤的传输通道（远端 -> 本地，单文件；putty=pscp / russh=SFTP）
    async fn download(
        &self,
        target: &Target,
        remote: &str,
        local: &std::path::Path,
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<()>;

    /// 批量取远端文件 sha256（上传预检 / 上传后校验 / 下载校验共用）。
    /// 缺失文件不出现在结果里（sha256sum 部分成功语义）；完全失败返回 Err，
    /// 由调用方决定 fail-open（上传前预检）还是判步骤失败（上传后校验）。
    async fn remote_sha256_batch(
        &self,
        target: &Target,
        remote_paths: &[String],
    ) -> anyhow::Result<HashMap<String, String>>;
}

/// SSH 目标的实际传输实现（§5.2 迁移策略）：旧配置缺省 = 兼容按 putty（升级前行为不变）
pub fn effective_transport(target: &Target) -> TransportKind {
    target.transport.unwrap_or(TransportKind::Putty)
}

/// 按 target 类型 + transport 字段构造传输实现（§5.1 实现计划表 v0.5 换防）
pub fn make_transport(target: Option<&Target>) -> anyhow::Result<std::sync::Arc<dyn RemoteTransport>> {
    match target.map(|t| &t.target_type) {
        Some(TargetType::Ssh { .. }) => {
            let t = target.expect("matched Some above");
            match effective_transport(t) {
                TransportKind::Russh => {
                    Ok(std::sync::Arc::new(russh::RusshTransport::new()))
                }
                TransportKind::Putty => {
                    let detection = putty::detect_putty_tools();
                    if !detection.found {
                        anyhow::bail!(
                            "目标「{}」选择 putty 传输，但未找到 PuTTY（plink/pscp）。\
                             请安装 PuTTY（安装目录通常在 Program Files、安装器会加入 PATH），\
                             或在 ⚙ 设置 → 🔧 工具管理选中 putty 指定套件目录；\
                             也可以在目标编辑器把「传输」切换为 russh（免装套件）",
                            t.name
                        );
                    }
                    Ok(std::sync::Arc::new(putty::PuttyTransport::from_detection(&detection)))
                }
            }
        }
        _ => Ok(std::sync::Arc::new(local::LocalTransport)),
    }
}

/// password 认证的密码来源：临时密码（连接测试）优先，其次 Windows Credential Manager。
/// putty / russh 两条传输路径共用（§14：密码不落 YAML）。
pub(crate) fn resolve_target_password(
    target: &Target,
    transient_password: Option<&str>,
) -> anyhow::Result<String> {
    if let Some(p) = transient_password {
        return Ok(p.to_string());
    }
    let key = target.cred_key.clone().unwrap_or_else(|| target.name.clone());
    match crate::secrets::get_password(&key) {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(anyhow::anyhow!(
            "目标「{}」未存储密码（凭据键: {key}）：\
             请在 🎯 目标管理中配置，或改用 key / agent 认证",
            target.name
        )),
        Err(e) => Err(e.context(format!(
            "读取目标「{}」的存储密码失败（凭据键: {key}）",
            target.name
        ))),
    }
}

/// 连接测试 + 服务器体检，按目标传输分发（russh 进程内 / putty 走 plink）。
/// UI 目标编辑器与 CLI test-conn 共用；transient_password 支持表单临时密码。
pub fn probe_target(
    target: &Target,
    transient_password: Option<&str>,
) -> Result<(putty::ServerInfo, u128), String> {
    match effective_transport(target) {
        TransportKind::Russh => {
            // 调用方在 std::thread 上同步等待：russh 需要临时 runtime 承载
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("初始化异步运行时失败: {e}"))?;
            rt.block_on(russh::probe_server_russh(target, transient_password))
        }
        TransportKind::Putty => putty::probe_server_with(target, transient_password),
    }
}

/// 轮询间隔（step_type=wait）
pub const WAIT_POLL_SECONDS: u64 = 5;

/// outputs 捕获缓冲上限（1MB）：outputs 只取 stdout 首个正则匹配，
/// 超限后的行对捕获无用却会无界吃内存（GB 级构建日志场景）
const CAPTURE_MAX_BYTES: usize = 1024 * 1024;

/// 在 env 副本上把 dir 前置到 PATH（env 无 PATH 项时只插入 dir；
/// 进程原有 PATH 由 spawn 时的 merged_env 追加，避免重复）
pub fn with_path_prepended(
    mut env: BTreeMap<String, String>,
    dir: &std::path::Path,
) -> BTreeMap<String, String> {
    let key = env
        .keys()
        .find(|k| k.eq_ignore_ascii_case("PATH"))
        .cloned()
        .unwrap_or_else(|| "PATH".to_string());
    let mut paths = vec![dir.to_path_buf()];
    if let Some(current) = env.get(&key) {
        paths.extend(std::env::split_paths(current));
    }
    let joined = join_paths_lenient(&paths);
    env.insert(key, joined.to_string_lossy().to_string());
    env
}

/// 注入子进程前合并 PATH：显式提供的 PATH 在前，进程原有 PATH 追加在后。
/// 否则步骤 env 里设置一次 PATH 就会把系统目录整个顶掉。
pub(crate) fn merged_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = env.clone();
    let Some((key, value)) = env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(k, v)| (k.clone(), v.clone()))
    else {
        return out;
    };
    out.remove(&key);
    let mut paths = std::env::split_paths(&value).collect::<Vec<_>>();
    if let Ok(sys) = std::env::var("PATH") {
        paths.extend(std::env::split_paths(&sys));
    }
    let joined = join_paths_lenient(&paths);
    out.insert(key, joined.to_string_lossy().to_string());
    out
}

/// join_paths 的宽容版：某分量含平台分隔符（Windows 文件名合法字符，如 `C:\a;b\bin`）
/// 会让整个 join 报错——直接 unwrap_or_default 会把 PATH 清成空串，步骤所有命令
/// 找不到且报错完全指向别处。这里剔除非法分量降级拼接（保住其余 PATH）
fn join_paths_lenient(paths: &[std::path::PathBuf]) -> std::ffi::OsString {
    if let Ok(j) = std::env::join_paths(paths) {
        return j;
    }
    let ok: Vec<_> = paths
        .iter()
        .filter(|p| std::env::join_paths(std::iter::once(*p)).is_ok())
        .collect();
    std::env::join_paths(ok).unwrap_or_default()
}

/// 子进程输出按行解码：优先按 UTF-8（远端 Linux 的 plink 输出、node 系工具）；
/// 非 UTF-8 时按控制台 OEM 代码页兜底——中文 Windows 为 cp936/GBK，
/// cmd 内置命令（echo）与 JVM 系工具的管道输出都是这个编码。
pub(crate) fn decode_console_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => decode_with_oem_codepage(bytes),
    }
}

/// 组合「cd <工作目录> && <命令>」（russh / putty 两个远端传输共用）。
/// - 空命令直接报错：此前会拼出 `cd 'dir' && `，远端 shell 报一条费解的
///   语法错误；env 注入对远端 shell 本就不生效，空命令步骤没有意义
/// - 工作目录首位的 ~ 保持不带引号：单引号会阻止 shell 展开 ~——
///   work_root / working_dir 写 `~/deploy` 是常见习惯。`cd ~'/rest'` 中
///   ~ 在词首未加引号照常展开，其余段照旧单引号防拆词
pub(crate) fn compose_remote_command(
    working_dir: &str,
    command: &str,
) -> anyhow::Result<String> {
    if command.trim().is_empty() {
        anyhow::bail!("命令为空（远端步骤请写实际命令；env 注入不影响远端 shell）");
    }
    let wd = working_dir.trim();
    if wd.is_empty() {
        return Ok(command.to_string());
    }
    let cd = if wd == "~" || wd.starts_with("~/") {
        format!("cd ~'{}'", crate::transport::putty::escape_posix_single_quote(&wd[1..]))
    } else {
        format!("cd '{}'", crate::transport::putty::escape_posix_single_quote(wd))
    };
    Ok(format!("{cd} && {command}"))
}

#[cfg(windows)]
fn decode_with_oem_codepage(bytes: &[u8]) -> String {
    use winapi::um::stringapiset::MultiByteToWideChar;
    use winapi::um::winnls::GetOEMCP;

    if bytes.is_empty() {
        return String::new();
    }
    unsafe {
        // 每字节至多产生 2 个 UTF-16 单元（DBCS 情况），多留一倍
        let mut wide = vec![0u16; bytes.len() * 2];
        let n = MultiByteToWideChar(
            GetOEMCP(),
            0, // 不带 MB_ERR_INVALID_CHARS：宽松解码，坏字节不报错
            bytes.as_ptr() as *const i8, // winapi CHAR = i8
            bytes.len() as i32,
            wide.as_mut_ptr(),
            wide.len() as i32,
        );
        if n > 0 {
            wide.truncate(n as usize);
            String::from_utf16_lossy(&wide)
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}

#[cfg(not(windows))]
fn decode_with_oem_codepage(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_kind_dispatch_legacy_defaults_to_putty() {
        use crate::models::{AuthMethod, TransportKind};
        let mut t = Target {
            name: "t".into(),
            target_type: TargetType::Ssh {
                host: "h".into(),
                port: 22,
                user: "u".into(),
                auth: AuthMethod::None,
                host_key: None,
                jump: None,
            },
            transport: None,
            ..Default::default()
        };
        // 旧配置缺 transport 字段 = 兼容按 putty（升级前行为不变，§5.2 迁移策略）
        assert_eq!(effective_transport(&t), TransportKind::Putty);
        t.transport = Some(TransportKind::Russh);
        assert_eq!(effective_transport(&t), TransportKind::Russh);
        t.transport = Some(TransportKind::Putty);
        assert_eq!(effective_transport(&t), TransportKind::Putty);
    }

    #[test]
    fn make_transport_russh_and_local_do_not_require_putty() {
        use crate::models::{AuthMethod, TransportKind};
        // russh 目标：构造期不探测 PuTTY 套件（无 PuTTY 环境照常可用，§5 验收清单）
        let t = Target {
            name: "t".into(),
            target_type: TargetType::Ssh {
                host: "h".into(),
                port: 22,
                user: "u".into(),
                auth: AuthMethod::None,
                host_key: None,
                jump: None,
            },
            transport: Some(TransportKind::Russh),
            ..Default::default()
        };
        assert!(make_transport(Some(&t)).is_ok());
        // 本机目标：无 SSH 语义，恒走 LocalTransport
        assert!(make_transport(None).is_ok());
        let local = Target { name: "l".into(), target_type: TargetType::Local, ..Default::default() };
        assert!(make_transport(Some(&local)).is_ok());
    }

    #[test]
    fn path_helpers_prepend_and_merge() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), "C:\\a".to_string());

        let env = with_path_prepended(env, std::path::Path::new("C:\\bin"));
        let paths: Vec<_> = std::env::split_paths(&env["PATH"]).collect();
        assert_eq!(paths[0], std::path::Path::new("C:\\bin"));
        assert_eq!(paths[1], std::path::Path::new("C:\\a"));

        let merged = merged_env(&env);
        let merged_paths: Vec<_> = std::env::split_paths(&merged["PATH"]).collect();
        assert_eq!(merged_paths[0], std::path::Path::new("C:\\bin"));
        assert_eq!(merged_paths[1], std::path::Path::new("C:\\a"));
        // 进程 PATH 追加在后面
        assert!(merged_paths.len() > 2);
    }

    #[test]
    fn console_decode_prefers_utf8() {
        // UTF-8 输出（远端 plink / node 系工具）必须走严格 UTF-8 路径
        assert_eq!(decode_console_bytes("中文 ok\r\n".as_bytes()), "中文 ok\r\n");
    }

    #[cfg(windows)]
    #[test]
    fn console_decode_falls_back_to_oem_codepage() {
        // GBK 编码的 "中文"（D6D0 CEC4）不是合法 UTF-8，应按 OEM 代码页还原；
        // 仅在中文 Windows（OEMCP=936）上断言结果，其他代码页下只要求不 panic
        let gbk = [0xD6u8, 0xD0, 0xCE, 0xC4];
        let cp = unsafe { winapi::um::winnls::GetOEMCP() };
        let decoded = decode_console_bytes(&gbk);
        if cp == 936 {
            assert_eq!(decoded, "中文");
        }
    }

    /// cd 组合：空命令报错（不再拼出 `cd 'dir' && ` 的费解语法错误）、
    /// 工作目录首位的 ~ 不加引号（单引号会阻止 shell 展开 ~）
    #[test]
    fn compose_remote_command_handles_empty_and_tilde() {
        assert_eq!(compose_remote_command("", "echo x").unwrap(), "echo x");
        assert!(compose_remote_command("", "   ").is_err(), "空命令应报错");
        let c = compose_remote_command("~/deploy", "echo x").unwrap();
        assert_eq!(c, "cd ~'/deploy' && echo x");
        assert_eq!(compose_remote_command("~", "echo x").unwrap(), "cd ~'' && echo x");
        let sp = compose_remote_command("/opt/My App", "echo x").unwrap();
        assert_eq!(sp, "cd '/opt/My App' && echo x");
        // 路径含单引号：POSIX '\'' 转义照常生效
        let q = compose_remote_command("/opt/it's", "echo x").unwrap();
        assert_eq!(q, "cd '/opt/it'\\''s' && echo x");
    }
}
