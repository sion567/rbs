//! russh 进程内 SSH 传输（v0.5 默认传输，设计文档 §5.2）。
//!
//! - 连接语义与 plink 现状一致：每步/每作业新建连接，**不做透明重连状态机**；
//!   断连直接失败，落引擎既有兜底（upload 默认重试 1 次 + 完整性校验 + on_failure: retry）
//! - keepalive 30s + 连接超时 10s（openssh.rs 硬化三件套语义移植）
//! - 主机键 TOFU：check_server_key 回调算 SHA256 指纹与目标 host_key 比对，
//!   未设置 = 拒连并给出指引（与 plink -hostkey 同一 UX，不自动信任）
//! - 跳板机（jump）：先连跳板并在其连接上开 direct-tcpip 通道，目标 SSH 握手
//!   整个跑在隧道流上（SSH ProxyJump 语义，单级）；跳板/目标各自 TOFU，
//!   跳板侧错误统一带「跳板机（host:port）：」前缀（UI 据此区分指纹归属）
//! - 认证：password（凭据走协议内存参数，不进命令行/日志）/ key（OpenSSH 格式）；
//!   agent 与 PPK 见 authenticate() 内的人话指引
//! - upload / download 走 SFTP：远端路径按字面处理（putty.rs 的
//!   「远端路径含空格/shell 特殊字符」告警在 russh 路径不适用）
//!
//! 取消 = drop 连接（进程内实现，无子进程树，win_job 守护不适用）。

use super::{Cancelled, ExitStatus, LineBuffer, LogHandle, RemoteTransport, Stream};
use crate::models::{AuthMethod, Target, TargetType};
use crate::transport::putty::{
    escape_posix_single_quote, parse_server_info, parse_sha256sum_batch, ServerInfo, PROBE_CMD,
};
use anyhow::Context as _;
use async_trait::async_trait;
use russh::client::{AuthResult, Handle};
use russh::keys::PrivateKeyWithHashAlg;
use russh_sftp::client::SftpSession;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::broadcast;

/// 协议级 keepalive 间隔（§5.2）：治 VPN/NAT 掐空闲连接（plink 无 CLI 保活参数）
const KEEPALIVE_INTERVAL_SECS: u64 = 30;
/// keepalive 无响应次数上限：超限断连快速失败，不等步骤超时才发现链路已死
const KEEPALIVE_MAX: usize = 3;
/// 连接超时（TCP + 握手 + 认证）：openssh.rs 硬化件 ConnectTimeout 语义移植
const CONNECT_TIMEOUT_SECS: u64 = 10;
/// SFTP 传输块大小
const CHUNK_SIZE: usize = 64 * 1024;
/// 传输进度日志步长（16MB）：putty 路径有 pscp 的持续进度输出，
/// russh 对大文件全静默会像"卡住了"——至少给行星级反馈
const PROGRESS_EVERY_BYTES: u64 = 16 * 1024 * 1024;
const MB: u64 = 1024 * 1024;
/// 远端 sha256 批量探测超时（与 putty::remote_sha256_batch 对齐）
const SHA256_TIMEOUT_SECS: u64 = 30;

#[derive(Default)]
pub struct RusshTransport;

impl RusshTransport {
    pub fn new() -> Self {
        Self
    }
}

// ---------------------------------------------------------------------------
// 连接（TOFU + 认证）
// ---------------------------------------------------------------------------

/// 主机键 TOFU（§5.2）：算 SHA256 指纹与目标 host_key 比对；未登记一律拒连。
/// 指纹经 `seen` 记录下来，拒连后由 connect_error 组装人话指引。
struct ClientHandler {
    /// 目标配置的期望指纹（规范化 SHA256: 形式；None = 未登记）
    expected: Option<String>,
    seen: Arc<Mutex<Option<String>>>,
}

impl russh::client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fp = server_public_key
            .public_key()
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string();
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(fp.clone());
        Ok(self.expected.as_deref() == Some(fp.as_str()))
    }
}

struct Connection {
    handle: Handle<ClientHandler>,
    /// 跳板机连接（None = 直连）：到 VM 的隧道跑在跳板连接的 direct-tcpip 通道上，
    /// 跳板连接必须与 VM 连接同生命周期保活，drop 即拆隧道（取消语义 = drop 连接）。
    _jump_handle: Option<Handle<ClientHandler>>,
}

/// 客户端连接配置（openssh.rs 硬化三件套语义的移植载体，单测锁死）：
/// keepalive 30s ≈ ServerAliveInterval、keepalive_max 3 次无响应断连、
/// 无 GC 式闲置断连（长任务静默期由 keepalive 维持活性）；
/// 连接超时 10s ≈ ConnectTimeout 由 connect_and_auth 的 timeout 包裹实现。
fn hardened_client_config() -> Arc<russh::client::Config> {
    // 0.67 起 Config 标记 #[non_exhaustive]：结构体字面量 + ..default() 被禁止，
    // 只能先取默认再按字段覆写（默认值已含 inactivity_timeout: None / keepalive_max: 3）
    let mut cfg = russh::client::Config::default();
    cfg.keepalive_interval = Some(Duration::from_secs(KEEPALIVE_INTERVAL_SECS));
    cfg.keepalive_max = KEEPALIVE_MAX;
    cfg.inactivity_timeout = None;
    Arc::new(cfg)
}

/// 连接阶段统一包装（每跳一份）：CONNECT_TIMEOUT 罩住 TCP+握手+认证，
/// 认证也在超时罩内——服务器接受 TCP 但认证往返挂死时不至于无限等；
/// 取消在连接/认证阶段同样生效。`label` 仅用于超时文案（跳板目标可带「经跳板」提示）。
async fn connect_phase<T>(
    label: &str,
    cancel: &mut broadcast::Receiver<()>,
    fut: impl std::future::Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    let attempt = tokio::time::timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS), fut);
    tokio::select! {
        res = attempt => res.map_err(|_| {
            anyhow::anyhow!(
                "连接/认证超时（{CONNECT_TIMEOUT_SECS}s）——请检查网络 / 防火墙 / 主机地址: {label}"
            )
        })?,
        _ = cancel.recv() => Err(anyhow::Error::new(Cancelled)),
    }
}

/// 直连一跳：TCP + 握手 + 认证（connect_phase 罩内）。跳板模式下第 1 跳（连跳板）
/// 也走这里（jump 字段先展开成影子 Target）；VM 这跳由 connect_and_auth 经
/// connect_stream 走隧道流。
async fn connect_and_auth_inner(
    target: &Target,
    transient_password: Option<&str>,
    cancel: &mut broadcast::Receiver<()>,
) -> anyhow::Result<Handle<ClientHandler>> {
    let TargetType::Ssh {
        host,
        port,
        user,
        auth,
        host_key,
        ..
    } = &target.target_type
    else {
        anyhow::bail!("russh 传输仅支持 SSH 目标，收到目标「{}」", target.name);
    };
    let expected = normalize_expected_host_key(host_key.as_deref(), target)?;
    let seen = Arc::new(Mutex::new(None::<String>));
    let config = hardened_client_config();
    let handler = ClientHandler {
        expected: expected.clone(),
        seen: seen.clone(),
    };
    let label = format!("{host}:{port}");
    connect_phase(&label, cancel, async {
        let mut h = russh::client::connect(config, (host.as_str(), *port), handler)
            .await
            .map_err(|e| connect_error(&seen, expected.as_deref(), e))?;
        authenticate(&mut h, target, user, auth, transient_password).await?;
        Ok::<_, anyhow::Error>(h)
    })
    .await
}

/// 每次操作新建连接（§5.2 连接语义）：目标可选配置跳板机（jump）——
/// 第 1 跳连跳板并认证，在其连接上开 direct-tcpip 通道隧道到目标 SSH 端口，
/// 第 2 跳（VM 的 SSH 握手）整个跑在隧道流上（connect_stream）。
/// 每跳各自套 CONNECT_TIMEOUT + 取消响应。错误归属约定（UI 指纹一键登记依赖）：
/// 跳板侧错误统一加「跳板机（host:port）：」前缀；VM 侧文案保持原样不带前缀。
async fn connect_and_auth(
    target: &Target,
    transient_password: Option<&str>,
    cancel: &mut broadcast::Receiver<()>,
) -> anyhow::Result<Connection> {
    let TargetType::Ssh {
        host,
        port,
        user,
        auth,
        host_key,
        jump,
    } = &target.target_type
    else {
        anyhow::bail!("russh 传输仅支持 SSH 目标，收到目标「{}」", target.name);
    };
    let Some(jump_cfg) = jump else {
        let handle = connect_and_auth_inner(target, transient_password, cancel).await?;
        return Ok(Connection {
            handle,
            _jump_handle: None,
        });
    };

    // —— 第 1 跳：跳板机 ——
    // 影子 Target：jump 字段展开成裸 SSH 目标，复用整条 连接+认证+TOFU+凭据 路径；
    // 密码独立存储，凭据键 = 目标凭据键 + /jump 后缀（{项目}/{目标}/jump）。
    let jump_label = format!("{}:{}", jump_cfg.host, jump_cfg.port);
    let jump_target = Target {
        name: target.name.clone(),
        target_type: TargetType::Ssh {
            host: jump_cfg.host.clone(),
            port: jump_cfg.port,
            user: jump_cfg.user.clone(),
            auth: jump_cfg.auth.clone(),
            host_key: jump_cfg.host_key.clone(),
            jump: None,
        },
        transport: None,
        work_root: None,
        env: Default::default(),
        cred_key: target.cred_key.as_ref().map(|k| format!("{k}/jump")),
    };
    // 跳板错误统一加前缀（平铺消息，不用 context——probe/UI 只打顶层 Display）；
    // 取消错误保持类型化，引擎的 Cancelled 判定不被前缀破坏
    let preface_jump = |e: anyhow::Error| {
        if super::is_cancelled(&e) {
            e
        } else {
            anyhow::anyhow!("跳板机（{jump_label}）：{e:#}")
        }
    };
    let jump_handle = connect_and_auth_inner(&jump_target, None, cancel)
        .await
        .map_err(preface_jump)?;

    // —— 第 2 跳：隧道上的 VM 连接 ——
    // 整段（direct-tcpip 通道 + 握手 + 认证）罩在一跳的 CONNECT_TIMEOUT 内；
    // 错误不加跳板前缀：VM 的 TOFU 指纹指引保持原格式，一键登记零改动生效。
    // 通道目标地址由跳板侧解析——jump.host 填宿主机上可见的 VM 地址（virbr0 内网 IP）。
    let vm_label = format!("{host}:{port}（经跳板 {jump_label}）");
    let expected = normalize_expected_host_key(host_key.as_deref(), target)?;
    let seen = Arc::new(Mutex::new(None::<String>));
    let config = hardened_client_config();
    let handler = ClientHandler {
        expected: expected.clone(),
        seen: seen.clone(),
    };
    let handle = connect_phase(&vm_label, cancel, async {
        let channel = jump_handle
            .channel_open_direct_tcpip(host.as_str(), u32::from(*port), "127.0.0.1", 0)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "跳板机（{jump_label}）无法建立到 {host}:{port} 的隧道: {e} \
                     ——请确认 VM 已开机，且 jump.host 填的是跳板上可见的 VM 地址"
                )
            })?;
        let mut h = russh::client::connect_stream(config, channel.into_stream(), handler)
            .await
            .map_err(|e| connect_error(&seen, expected.as_deref(), e))?;
        authenticate(&mut h, target, user, auth, transient_password).await?;
        Ok::<_, anyhow::Error>(h)
    })
    .await?;
    Ok(Connection {
        handle,
        _jump_handle: Some(jump_handle),
    })
}

/// 目标 host_key → 规范化 SHA256 指纹。russh 路径只认 SHA256 形式：
/// 手头只有 MD5 指纹时请改用连接测试输出中的 SHA256 值，或把该目标切回 putty 传输
fn normalize_expected_host_key(raw: Option<&str>, target: &Target) -> anyhow::Result<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let norm = crate::transport::putty::normalize_host_key(raw).ok_or_else(|| {
        anyhow::anyhow!(
            "主机键指纹格式无效（当前值「{raw}」）：应为 SHA256: 开头的服务器指纹，\
             可从连接测试输出中选中复制"
        )
    })?;
    if !norm.starts_with("SHA256:") {
        anyhow::bail!(
            "russh 传输只支持 SHA256 主机键指纹（当前为 MD5 形式）：\
             请改用连接测试输出中的 SHA256:… 指纹，或把目标「{}」的传输切回 putty",
            target.name
        );
    }
    Ok(Some(norm))
}

/// 连接失败的错误组装：见到指纹但未匹配 = TOFU 拒连，给指纹指引；
/// 其余按原始错误透传
fn connect_error(
    seen: &Arc<Mutex<Option<String>>>,
    expected: Option<&str>,
    e: russh::Error,
) -> anyhow::Error {
    let seen_fp = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(fp) = &seen_fp {
        match expected {
            Some(exp) if fp != exp => {
                return anyhow::anyhow!(
                    "服务器指纹不匹配：配置为 {exp}，服务器实际为 {fp}。\n\
                     若服务器确实更换过（重装/换机），更新目标配置的「主机键指纹」后重试"
                );
            }
            None => {
                return anyhow::anyhow!(
                    "该主机尚未登记主机键指纹（TOFU，不自动信任）：\n\
                     把服务器指纹 {fp} 填入目标配置的「主机键指纹」字段后重试"
                );
            }
            _ => {}
        }
    }
    anyhow::anyhow!("连接失败: {e}")
}

async fn authenticate(
    handle: &mut Handle<ClientHandler>,
    target: &Target,
    user: &str,
    auth: &AuthMethod,
    transient_password: Option<&str>,
) -> anyhow::Result<()> {
    match auth {
        AuthMethod::Password { .. } => {
            // 密码走协议内存参数，不进命令行 / 日志（§5.7；对比 plink -pw 的进程列表暴露窗口）
            let pwd = super::resolve_target_password(target, transient_password)?;
            match handle.authenticate_password(user, pwd).await? {
                AuthResult::Success => Ok(()),
                other => anyhow::bail!(
                    "认证失败（密码）：用户 {user} 被服务器拒绝（{other:?}）——\
                     请检查用户名 / 密码，或在目标管理重新保存密码"
                ),
            }
        }
        AuthMethod::Key { path } => {
            if path.to_ascii_lowercase().ends_with(".ppk") {
                anyhow::bail!(
                    "russh 传输不支持 PuTTY PPK 私钥（{path}）：\
                     请用 PuTTY 自带的 puttygen 转换为 OpenSSH 格式 \
                     （puttygen \"{path}\" -O private-openssh -o \"{path}.pem\"）后改用转换产物，\
                     或把该目标的传输切回 putty"
                );
            }
            let key = russh::keys::load_secret_key(path, None)
                .map_err(|e| anyhow::anyhow!("加载私钥失败（{path}）: {e}"))?;
            // RSA 私钥按服务器支持的最高哈希签名（裸 ssh-rsa/SHA-1 已被现代服务端禁用）。
            // best_supported_rsa_hash 返回嵌套 Option：外层 None = 服务器不支持 RSA 哈希协商
            let hash = handle.best_supported_rsa_hash().await?.flatten();
            match handle
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await?
            {
                AuthResult::Success => Ok(()),
                other => anyhow::bail!(
                    "认证失败（私钥）：用户 {user} 被服务器拒绝（{other:?}）——\
                     请确认公钥已加到远端 authorized_keys"
                ),
            }
        }
        AuthMethod::Agent => anyhow::bail!(
            "russh 传输暂不支持 agent（Pageant）认证：请改用 password / key 认证，\
             或把该目标的传输切回 putty"
        ),
        AuthMethod::None => anyhow::bail!(
            "目标「{}」未配置认证方式（auth: password / key / agent）",
            target.name
        ),
    }
}

// ---------------------------------------------------------------------------
// 远端命令执行
// ---------------------------------------------------------------------------

/// 单连接单命令执行。log = Some 逐行转发输出（exec 步骤）；None 只收集输出
/// （sha256 批量探测等内部命令，输出不进控制台）。返回 (stdout 全文, 退出码, stderr 全文)。
/// stdout/stderr 全文仅在 log = None 时收集——exec 步骤的输出捕获走 LogHandle
/// 的独立捕获缓冲，此前无条件整流缓冲一个大 String 纯属白占内存。
/// stderr 全文同口径收集：sha256sum 失败时附诊断（putty 路径有 stderr，对齐）
async fn run_remote_command(
    handle: &mut Handle<ClientHandler>,
    command: &str,
    log: Option<&LogHandle>,
    cancel: &mut broadcast::Receiver<()>,
) -> anyhow::Result<(String, i32, String)> {
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, command).await?;
    let mut stdout_lines = LineBuffer::default();
    let mut stderr_lines = LineBuffer::default();
    let mut all_stdout = String::new();
    let mut all_stderr = String::new();
    let mut exit_code: Option<u32> = None;
    loop {
        let msg = tokio::select! {
            m = channel.wait() => m,
            // 取消 = 放弃连接：Handle drop 关闭传输，远端进程随会话终止
            _ = cancel.recv() => return Err(anyhow::Error::new(Cancelled)),
        };
        match msg {
            Some(russh::ChannelMsg::Data { ref data }) => {
                let collect = log.is_none();
                stdout_lines.pump(data.as_ref(), |line| {
                    if let Some(l) = log {
                        l.line(Stream::Stdout, &line);
                    }
                    if collect {
                        all_stdout.push_str(&line);
                        all_stdout.push('\n');
                    }
                });
            }
            Some(russh::ChannelMsg::ExtendedData { ref data, .. }) => {
                let collect = log.is_none();
                stderr_lines.pump(data.as_ref(), |line| {
                    if let Some(l) = log {
                        l.line(Stream::Stderr, &line);
                    }
                    if collect {
                        all_stderr.push_str(&line);
                        all_stderr.push('\n');
                    }
                });
            }
            Some(russh::ChannelMsg::ExitStatus { exit_status }) => exit_code = Some(exit_status),
            Some(russh::ChannelMsg::Eof) => {}
            Some(russh::ChannelMsg::Close) | None => break,
            _ => {}
        }
    }
    let flush_stdout = |line: String| {
        if let Some(l) = log {
            l.line(Stream::Stdout, &line);
        }
        if log.is_none() {
            all_stdout.push_str(&line);
            all_stdout.push('\n');
        }
    };
    stdout_lines.flush(flush_stdout);
    stderr_lines.flush(|line| {
        if let Some(l) = log {
            l.line(Stream::Stderr, &line);
        }
        if log.is_none() {
            all_stderr.push_str(&line);
            all_stderr.push('\n');
        }
    });
    Ok((
        all_stdout,
        exit_code.map(|c| c as i32).unwrap_or(-1),
        all_stderr,
    ))
}

/// 内部命令用的取消信道：Sender 活在调用作用域内（否则 recv 立即 Closed 误触发取消）
fn internal_cancel() -> (broadcast::Sender<()>, broadcast::Receiver<()>) {
    broadcast::channel(1)
}

/// 展开 russh SFTP 远端路径开头的 `~`。SFTP 协议不展开波浪号（OpenSSH sftp-server
/// 按字面处理——`~/x` 会静默创建名为 `~` 的目录，数据落错位置且无任何报错；
/// putty 的 pscp 经远端 shell 会正常展开，此处对齐两路径行为）。
/// `~user` 形式不支持，明确报错指引。不带 `~` 的路径原样返回（零开销）
async fn expand_remote_tilde(
    handle: &mut Handle<ClientHandler>,
    path: &str,
    cancel: &mut broadcast::Receiver<()>,
) -> anyhow::Result<String> {
    let trimmed = path.trim();
    if !trimmed.starts_with('~') {
        return Ok(path.to_string());
    }
    let rest = if trimmed == "~" {
        ""
    } else {
        trimmed.strip_prefix("~/").ok_or_else(|| {
            anyhow::anyhow!("远端路径不支持 ~user 形式: {path}——请写绝对路径或以 ~/ 开头")
        })?
    };
    let (home, _code, _stderr) = run_remote_command(handle, "echo $HOME", None, cancel).await?;
    let home = home.trim();
    if home.is_empty() {
        anyhow::bail!("无法解析远端 HOME（路径以 ~ 开头）: {path}——请改写绝对路径");
    }
    Ok(if rest.is_empty() {
        home.to_string()
    } else {
        format!("{}/{}", home.trim_end_matches('/'), rest)
    })
}

// ---------------------------------------------------------------------------
// SFTP（upload / download，§5.3 传输行为变化）
// ---------------------------------------------------------------------------

async fn sftp_session(handle: &mut Handle<ClientHandler>) -> anyhow::Result<SftpSession> {
    let channel = handle.channel_open_session().await?;
    // 先声明 sftp 子系统（服务端据此切换到 SFTP 协议处理），再交给 SftpSession
    channel
        .request_subsystem(true, "sftp")
        .await
        .context("请求 sftp 子系统失败")?;
    SftpSession::new(channel.into_stream())
        .await
        .context("SFTP 会话建立失败（服务端未启用 sftp 子系统？可在目标编辑器把传输切回 putty 走 pscp）")
}

/// 逐级创建远端目录；已存在的 create_dir 失败忽略，真正失败在后续 open/create 暴露
async fn sftp_mkdir_p(sftp: &SftpSession, path: &str) {
    let mut cur = String::new();
    for part in path.split('/') {
        if part.is_empty() {
            continue; // 绝对路径前导空段
        }
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        let _ = sftp.create_dir(&cur).await;
    }
}

/// 远端路径的父目录（"a/b/c" → "a/b"；无父级返回 None）
fn parent_dir(path: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    match path.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(i) => Some(path[..i].to_string()),
        None => None,
    }
}

async fn upload_file(
    sftp: &SftpSession,
    local: &Path,
    remote: &str,
    log: &LogHandle,
    cancel: &mut broadcast::Receiver<()>,
) -> anyhow::Result<()> {
    if let Some(parent) = parent_dir(remote) {
        sftp_mkdir_p(sftp, &parent).await;
    }
    let mut src = std::fs::File::open(local)
        .with_context(|| format!("读取本地文件失败: {}", local.display()))?;
    let mut dst = sftp
        .create(remote.to_string())
        .await
        .with_context(|| format!("远端打开写入失败: {remote}（路径无权限？）"))?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let total = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
    let (mut sent, mut last_report) = (0u64, 0u64);
    loop {
        // 本地磁盘读 64KB 同步执行（SSD 微秒级，不值得 spawn_blocking 拆碎片）
        let n = std::io::Read::read(&mut src, &mut buf)
            .with_context(|| format!("读取本地文件失败: {}", local.display()))?;
        if n == 0 {
            break;
        }
        tokio::select! {
            w = dst.write_all(&buf[..n]) => w?,
            _ = cancel.recv() => return Err(anyhow::Error::new(Cancelled)),
        }
        sent += n as u64;
        if sent - last_report >= PROGRESS_EVERY_BYTES {
            last_report = sent;
            log.line(
                Stream::Stdout,
                format!("[upload] 进度 {} MB / {} MB", sent / MB, total / MB),
            );
        }
    }
    dst.flush().await?;
    // shutdown = SFTP close：等服务端确认后返回（putty 路径由 pscp 保证）
    dst.shutdown().await?;
    Ok(())
}

/// 目录递归上传：远端路径即目标目录，内容逐级合并（§5.9 目录映射
/// `target/config/ -> /opt/app/config/` 语义；pscp -r 的嵌套行为不在此复刻，
/// 引擎对目录上传本就跳过校验并建议先 pack）。
/// async fn 递归必须装箱（E0733）：手动 Box::pin 返回。
/// 目录符号链接 / junction 不跟随（与 pack.rs 防环同款）：自引用源目录会把
/// 栈与内存打爆，且全程不触达文件导致取消信号无从观察；深度上限兜底。
fn upload_dir<'a>(
    sftp: &'a SftpSession,
    local: &'a Path,
    remote: String,
    log: &'a LogHandle,
    cancel: &'a mut broadcast::Receiver<()>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
    upload_dir_inner(sftp, local, remote, log, cancel, 0)
}

const UPLOAD_DIR_MAX_DEPTH: usize = 64;

fn upload_dir_inner<'a>(
    sftp: &'a SftpSession,
    local: &'a Path,
    remote: String,
    log: &'a LogHandle,
    cancel: &'a mut broadcast::Receiver<()>,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
    Box::pin(async move {
        if depth > UPLOAD_DIR_MAX_DEPTH {
            anyhow::bail!(
                "目录层级超过 {UPLOAD_DIR_MAX_DEPTH} 层，停止上传: {}（疑似符号链接环路）",
                local.display()
            );
        }
        sftp_mkdir_p(sftp, &remote).await;
        let entries = std::fs::read_dir(local)
            .with_context(|| format!("读取目录失败: {}", local.display()))?;
        for entry in entries {
            let entry = entry?;
            let child_local = entry.path();
            // file_type() 不跟随链接：目录链接（含 junction）跳过，防环
            let ft = entry.file_type().with_context(|| {
                format!("读取条目类型失败: {}", child_local.display())
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_remote = format!("{}/{}", remote.trim_end_matches('/'), name);
            if ft.is_dir() {
                upload_dir_inner(sftp, &child_local, child_remote, log, cancel, depth + 1).await?;
            } else if ft.is_file() {
                upload_file(sftp, &child_local, &child_remote, log, cancel).await?;
            } else if ft.is_symlink() && child_local.is_file() {
                // 指向文件的链接按内容上传（与 pack.rs 同语义，此前静默漏传）；
                // 指向目录的链接不跟随（is_file 跟随链接判定为 false），防环
                upload_file(sftp, &child_local, &child_remote, log, cancel).await?;
            }
        }
        Ok(())
    })
}

#[async_trait]
impl RemoteTransport for RusshTransport {
    async fn exec(
        &self,
        target: &Target,
        command: &str,
        working_dir: &str,
        _env: &BTreeMap<String, String>,
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<ExitStatus> {
        let mut conn = connect_and_auth(target, None, cancel).await?;
        // cd 组合共用（空命令报错 / ~ 展开语义），见 mod.rs
        let full_command = super::compose_remote_command(working_dir, command)?;
        // env 与 putty 行为对齐：不影响远端 shell（远端变量请写在命令里）
        let (_, code, _) =
            run_remote_command(&mut conn.handle, &full_command, Some(log), cancel).await?;
        Ok(ExitStatus::from_code(code))
    }

    async fn upload(
        &self,
        target: &Target,
        local: &Path,
        remote: &str,
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<()> {
        if !local.exists() {
            anyhow::bail!("上传源不存在: {}", local.display());
        }
        let mut conn = connect_and_auth(target, None, cancel).await?;
        // SFTP 不展开波浪号（putty 的 pscp 经远端 shell 会展开）——
        // `~/x` 否则会静默创建名为 ~ 的目录，先展开对齐两路径行为
        let remote = expand_remote_tilde(&mut conn.handle, remote, cancel).await?;
        let sftp = sftp_session(&mut conn.handle).await?;
        if local.is_dir() {
            upload_dir(&sftp, local, remote, log, cancel).await
        } else {
            upload_file(&sftp, local, &remote, log, cancel).await
        }
    }

    /// 批量上传：单连接单 SFTP 会话——N 个映射只付 1 次握手
    ///（逐条 upload 的默认实现每条都完整连接，多 jar 场景是主要耗时）
    async fn upload_many(
        &self,
        target: &Target,
        items: &[(std::path::PathBuf, String)],
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut conn = connect_and_auth(target, None, cancel).await?;
        let sftp = sftp_session(&mut conn.handle).await?;
        for (local, remote) in items {
            let remote = expand_remote_tilde(&mut conn.handle, remote, cancel).await?;
            log.line(
                Stream::Stdout,
                format!("[upload] {} -> {}", local.display(), remote),
            );
            if local.is_dir() {
                upload_dir(&sftp, local, remote, log, cancel).await?;
            } else {
                upload_file(&sftp, local, &remote, log, cancel).await?;
            }
        }
        Ok(())
    }

    async fn download(
        &self,
        target: &Target,
        remote: &str,
        local: &Path,
        log: &LogHandle,
        cancel: &mut broadcast::Receiver<()>,
    ) -> anyhow::Result<()> {
        let mut conn = connect_and_auth(target, None, cancel).await?;
        let remote = expand_remote_tilde(&mut conn.handle, remote, cancel).await?;
        let sftp = sftp_session(&mut conn.handle).await?;
        // 与 putty 路径一致：单文件下载（pscp 同样不支持裸目录；目录先 pack）。
        // 先写 .tmp 再改名：中途失败/取消不留残缺文件在目标路径冒充完整产物
        let mut src = sftp
            .open(remote.clone())
            .await
            .with_context(|| format!("远端打开失败: {remote}（文件不存在？目录请先 pack 成单文件）"))?;
        let tmp = local.with_extension("rbs-download.tmp");
        let write = async {
            let mut dst = std::fs::File::create(&tmp)
                .with_context(|| format!("创建本地文件失败: {}", tmp.display()))?;
            let mut buf = vec![0u8; CHUNK_SIZE];
            let (mut received, mut last_report) = (0u64, 0u64);
            loop {
                let n = tokio::select! {
                    r = src.read(&mut buf) => r?,
                    _ = cancel.recv() => return Err(anyhow::Error::new(Cancelled)),
                };
                if n == 0 {
                    break;
                }
                // 本地写盘同步执行（同 upload 的取舍）
                std::io::Write::write_all(&mut dst, &buf[..n])
                    .with_context(|| format!("写入本地文件失败: {}", tmp.display()))?;
                received += n as u64;
                if received - last_report >= PROGRESS_EVERY_BYTES {
                    last_report = received;
                    log.line(
                        Stream::Stdout,
                        format!("[download] 已接收 {} MB", received / MB),
                    );
                }
            }
            std::io::Write::flush(&mut dst)?;
            Ok(())
        };
        match write.await {
            Ok(()) => {}
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
        std::fs::rename(&tmp, local).with_context(|| {
            format!(
                "下载完成但改名失败（{} → {}）",
                tmp.display(),
                local.display()
            )
        })?;
        Ok(())
    }

    async fn remote_sha256_batch(
        &self,
        target: &Target,
        remote_paths: &[String],
    ) -> anyhow::Result<HashMap<String, String>> {
        if remote_paths.is_empty() {
            return Ok(HashMap::new());
        }
        let (tx, mut rx) = internal_cancel();
        let mut conn = connect_and_auth(target, None, &mut rx).await?;
        let joined = remote_paths
            .iter()
            .map(|p| format!("'{}'", escape_posix_single_quote(p)))
            .collect::<Vec<_>>()
            .join(" ");
        let result = tokio::time::timeout(
            Duration::from_secs(SHA256_TIMEOUT_SECS),
            run_remote_command(&mut conn.handle, &format!("sha256sum {joined}"), None, &mut rx),
        )
        .await
        .map_err(|_| anyhow::anyhow!("远端 sha256sum 超时（{SHA256_TIMEOUT_SECS}s）"))??;
        drop(tx);
        let (stdout, code, stderr) = result;
        let map = parse_sha256sum_batch(&stdout);
        if map.is_empty() && code != 0 {
            // stderr 诊断与 putty 路径对齐（此前只报退出码，丢失 "No such file" 等信息）
            let detail = stderr
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("无可解析输出");
            anyhow::bail!("远端 sha256sum 失败（退出码 {code}）: {detail}");
        }
        Ok(map)
    }
}

// ---------------------------------------------------------------------------
// 连接测试（russh 版 probe，与 putty::probe_server 同 UX）
// ---------------------------------------------------------------------------

/// 连接测试 + 服务器体检（russh 版）：同 putty::probe_server 的采集与解析
/// （PROBE_CMD + parse_server_info），错误带 TOFU 指纹指引。
/// 外层超时 = 命令 8s + 连接每跳 CONNECT_TIMEOUT（直连口径 8s 不变；跳板目标
/// 两跳各 10s，否则外层 8s 会先于连接超时误报）。
pub async fn probe_server_russh(
    target: &Target,
    transient_password: Option<&str>,
) -> Result<(ServerInfo, u128), String> {
    let started = std::time::Instant::now();
    let run = async {
        let (tx, mut rx) = internal_cancel();
        let mut conn = connect_and_auth(target, transient_password, &mut rx)
            .await
            .map_err(|e| e.to_string())?;
        let (out, _code, _stderr) = run_remote_command(&mut conn.handle, PROBE_CMD, None, &mut rx)
            .await
            .map_err(|e| e.to_string())?;
        drop(tx);
        Ok(parse_server_info(&out))
    };
    let jump_hops = u64::from(matches!(
        &target.target_type,
        TargetType::Ssh { jump: Some(_), .. }
    ));
    let probe_secs = 8 + 2 * CONNECT_TIMEOUT_SECS * jump_hops;
    match tokio::time::timeout(Duration::from_secs(probe_secs), run).await {
        Ok(Ok(info)) => Ok((info, started.elapsed().as_millis())),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!(
            "体检超时（{probe_secs}s）——请检查网络 / 防火墙 / 主机地址"
        )),
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod e2e;

#[cfg(test)]
mod tests {
    use super::*;

    fn ssh_target(auth: AuthMethod) -> Target {
        Target {
            name: "t".into(),
            target_type: TargetType::Ssh {
                host: "192.168.1.100".into(),
                port: 22,
                user: "builder".into(),
                auth,
                host_key: None,
                jump: None,
            },
            transport: Some(crate::models::TransportKind::Russh),
            work_root: None,
            env: BTreeMap::new(),
            cred_key: None,
        }
    }

    #[test]
    fn openssh_hardening_semantics_migrated() {
        // openssh.rs 删除后，其 build_ssh_args 三件套断言迁移到这里：
        // keepalive（ServerAliveInterval 语义）/ 断连上限 / 无闲置 GC。
        let cfg = hardened_client_config();
        assert_eq!(cfg.keepalive_interval, Some(Duration::from_secs(30)));
        assert_eq!(cfg.keepalive_max, 3, "3 次无响应即断连，不等步骤超时");
        assert_eq!(cfg.inactivity_timeout, None, "长任务静默期不因闲置被 GC 断连");
        // ConnectTimeout 语义：TCP+握手+认证 共享 10s 上限（connect_and_auth 包裹）
        assert_eq!(CONNECT_TIMEOUT_SECS, 10);
    }

    #[test]
    fn host_key_normalization_and_md5_rejection() {
        // SHA256 指纹规范化通过（复用 putty::normalize_host_key 的解析）
        let mut t = ssh_target(AuthMethod::Agent);
        if let TargetType::Ssh { host_key, .. } = &mut t.target_type {
            *host_key = Some(format!("  ssh-ed25519 255 {} \n", "SHA256:E4Wpmw1njCQ2d/UhkEpm9xMOTGDIZhgVLIsa0SnpGw4"));
        }
        let got = normalize_expected_host_key(
            if let TargetType::Ssh { host_key, .. } = &t.target_type { host_key.as_deref() } else { unreachable!() },
            &t,
        )
        .unwrap();
        assert_eq!(
            got.as_deref(),
            Some("SHA256:E4Wpmw1njCQ2d/UhkEpm9xMOTGDIZhgVLIsa0SnpGw4")
        );

        // MD5 指纹 → 明确报错（russh 只认 SHA256）
        let mut t2 = ssh_target(AuthMethod::Agent);
        if let TargetType::Ssh { host_key, .. } = &mut t2.target_type {
            *host_key = Some("aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99".to_string());
        }
        let err = normalize_expected_host_key(
            if let TargetType::Ssh { host_key, .. } = &t2.target_type { host_key.as_deref() } else { unreachable!() },
            &t2,
        )
        .unwrap_err();
        assert!(err.to_string().contains("SHA256"), "got: {err}");

        // 坏格式 → 与 plink 同样的人话报错
        let mut t3 = ssh_target(AuthMethod::Agent);
        if let TargetType::Ssh { host_key, .. } = &mut t3.target_type {
            *host_key = Some("SHA256:短了".to_string());
        }
        let err = normalize_expected_host_key(
            if let TargetType::Ssh { host_key, .. } = &t3.target_type { host_key.as_deref() } else { unreachable!() },
            &t3,
        )
        .unwrap_err();
        assert!(err.to_string().contains("主机键指纹格式无效"), "got: {err}");

        // None / 空串 = 未登记，不报错（TOFU 拒连发生在连接期）
        assert_eq!(normalize_expected_host_key(None, &t).unwrap(), None);
        assert_eq!(normalize_expected_host_key(Some("  "), &t).unwrap(), None);
    }

    #[test]
    fn connect_error_gives_tofu_guidance() {
        // 未登记指纹 + 见到服务器指纹 → 给「填入指纹」指引
        let seen = Arc::new(Mutex::new(Some("SHA256:abc".to_string())));
        let err = connect_error(&seen, None, russh::Error::UnknownKey);
        assert!(err.to_string().contains("把服务器指纹 SHA256:abc 填入"), "got: {err}");

        // 配置与实际不匹配 → 指纹不匹配提示
        let err = connect_error(&seen, Some("SHA256:xyz"), russh::Error::UnknownKey);
        assert!(err.to_string().contains("指纹不匹配"), "got: {err}");

        // 匹配但其他错误 → 透传（不会误报 TOFU）
        let err = connect_error(&seen, Some("SHA256:abc"), russh::Error::UnknownKey);
        assert!(!err.to_string().contains("指纹"), "got: {err}");

        // 没见到指纹（网络层失败）→ 透传
        let empty = Arc::new(Mutex::new(None::<String>));
        let err = connect_error(&empty, None, russh::Error::UnknownKey);
        assert!(err.to_string().contains("连接失败"), "got: {err}");
    }

    #[test]
    fn connect_rejects_non_ssh_target() {
        let t = Target { name: "l".into(), target_type: TargetType::Local, ..Default::default() };
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        // Connection 不必实现 Debug：match 取 Err，避免 unwrap_err 的 Debug 约束
        let (_tx, mut cancel) = tokio::sync::broadcast::channel(1);
        let err = match rt.block_on(connect_and_auth(&t, None, &mut cancel)) {
            Err(e) => e,
            Ok(_) => panic!("非 SSH 目标应被拒绝"),
        };
        assert!(err.to_string().contains("仅支持 SSH"), "got: {err}");
    }

    #[test]
    fn parent_dir_extraction() {
        assert_eq!(parent_dir("a/b/c").as_deref(), Some("a/b"));
        assert_eq!(parent_dir("/opt/app/x.jar").as_deref(), Some("/opt/app"));
        assert_eq!(parent_dir("/root").as_deref(), Some("/"));
        assert_eq!(parent_dir("file.jar"), None);
        assert_eq!(parent_dir("/opt/app/").as_deref(), Some("/opt"));
    }

    #[test]
    fn line_buffer_pumps_complete_lines_only() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let log = LogHandle::new(tx, 0);
        let mut lb = LineBuffer::default();
        // 一行中文 + \r\n：故意把多字节字符从中间切开喂入（SSH Data 块的真实
        // 边界行为）——按字节累积 + 行边界解码，不再落入 OEM 代码页乱码
        let text = "构建输出 hello\r\nwor";
        let bytes = text.as_bytes();
        let split = "构建输".len() - 1; // 切在「输」的 3 字节序列中间
        lb.pump(&bytes[..split], |line| log.line(Stream::Stdout, line));
        lb.pump(&bytes[split..], |line| log.line(Stream::Stdout, line));
        lb.pump(b"ld\n", |line| log.line(Stream::Stdout, line));
        lb.flush(|line| log.line(Stream::Stdout, line));
        drop(log);
        let mut lines = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let crate::models::LogEvent::Stdout { line, .. } = ev {
                lines.push(line);
            }
        }
        assert_eq!(lines, vec!["构建输出 hello", "world"]);
    }
}
