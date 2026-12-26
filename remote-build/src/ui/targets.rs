//! 🎯 目标管理：本项目目标定义的增删改（project.yaml 的 `targets:` 表）+ SSH 连接测试。
//!
//! v0.4 调整：目标**跟项目走**（§3.5）——不再有全局 targets.yaml；
//! 不同项目的 prod 可以是不同服务器。SSH 密码按 `{项目}/{目标}` 为键存入
//! Windows Credential Manager（§14），不落 YAML。

use crate::app::MainState;
use crate::models::{AuthMethod, JumpConfig, Target, TargetType, TransportKind};
use eframe::egui;
use egui::Color32;

/// 可创建的目标类型：local（本机）是每个项目自带的固定目标，不在此列——
/// 此前把「本地」放进类型下拉，选了 TargetType::Local 后表单整个切成本机面板、
/// 没有类型下拉可切回，等于把目标改废（#7）
const KINDS: [&str; 2] = ["SSH（远端 Linux）", "Kubernetes（远端集群，经本机 kubectl + kubeconfig）"];
const AUTHS: [&str; 4] = ["key（私钥文件）", "password（密码）", "agent（pageant）", "none"];
/// SSH 传输实现（v0.5 §5.2 换防）
const TRANSPORTS: [&str; 2] = ["russh（内置，默认）", "putty（PuTTY 套件兜底）"];

#[derive(Default)]
pub struct TargetEditorState {
    pub open: bool,
    /// 当前选中目标（project.yaml targets 表的键）
    pub selected: Option<String>,
    /// 窗口绑定哪个项目：程序化切换选中项目（如 watch 自动重跑）时表单缓冲
    /// 与新项目对不上——置空选择，与 settings 的 ToolEditorState 同款防线
    pub bound_project: Option<String>,
    /// 名称输入缓冲（重命名用）
    pub name_buf: String,
    pub kind_idx: usize,
    pub auth_idx: usize,
    pub transport_idx: usize,
    /// 旧配置未写 transport 字段（兼容按 putty 执行）：表单给出可切换提示
    pub transport_was_unset: bool,
    /// 新密码输入（写时才读；留空 = 不修改已存密码）
    pub password_buf: String,
    /// Credential Manager 里是否已存密码
    pub password_saved: bool,
    /// 跳板机认证下拉索引（jump 启用时独立于主目标的 auth_idx）
    pub jump_auth_idx: usize,
    /// 跳板机新密码输入（写时才读；留空 = 不修改已存密码）
    pub jump_password_buf: String,
    /// Credential Manager 里是否已存跳板机密码
    pub jump_password_saved: bool,
    /// 连接测试（后台线程）。载荷带发起时的目标名：测试在途时切换目标，
    /// 迟到的结果属于旧主机——不带名会渲染到新目标名下，指纹还会误登记
    pub test_rx: Option<std::sync::mpsc::Receiver<(String, Result<String, String>)>>,
    pub test_result: Option<(bool, String)>,
    /// 本次测试失败输出里提取到的服务器指纹（TOFU 首连 / 指纹更换场景）；
    /// 「📌 一键登记指纹」回填进「主机键指纹」字段，免手动拖选 43 位串
    pub seen_fp: Option<String>,
    /// local 目标的本机信息（后台采集一次，面板展示）
    pub local_info: Option<crate::env_detect::LocalSystemInfo>,
    pub local_info_rx: Option<std::sync::mpsc::Receiver<crate::env_detect::LocalSystemInfo>>,
    /// 「重新探测系统工具」后台任务（结果合并回 tools.yaml）
    pub redetect_rx: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    pub unsaved: bool,
    // 注意：host/port/user 等字段值不在编辑器状态里暂存——表单控件直接绑定
    // project.yaml targets 表的 Target 字段，改即内存副本（保存时落盘）。
    // 曾有一份冗余缓冲（host/user/kubeconfig…）只写不读，已删。
}

/// 当前项目的目标表（可变）；未选项目返回 None
fn scope_map_mut(
    main: &mut MainState,
) -> Option<&mut std::collections::BTreeMap<String, Target>> {
    let pi = main.selected_project?;
    Some(&mut main.projects[pi].project.targets)
}

/// 当前项目的目标表（只读）
fn scope_map_ref(main: &MainState) -> Option<&std::collections::BTreeMap<String, Target>> {
    main.selected_project
        .and_then(|pi| main.projects.get(pi))
        .map(|p| &p.project.targets)
}

/// 凭据键：{项目名}/{目标名}（§14，不同项目的同名目标密码互不干扰）
fn cred_key_for(main: &MainState, name: &str) -> String {
    let pname = main
        .selected_project
        .and_then(|pi| main.projects.get(pi))
        .map(|p| p.project.name.clone())
        .unwrap_or_default();
    format!("{pname}/{name}")
}

/// 跳板机密码的凭据键：目标键 + /jump 后缀（{项目}/{目标}/jump，§14）
fn jump_cred_key_for(main: &MainState, name: &str) -> String {
    format!("{}/jump", cred_key_for(main, name))
}

pub fn show(ctx: &egui::Context, main: &mut MainState) {
    // 窗口绑定项目检查：程序化切换选中项目（watch 自动重跑会改 selected_project）
    // 后，表单缓冲（名称/类型下拉/凭据状态）还挂着旧项目的目标——置空选择重走
    // 默认选中，缓冲随 load_buffers 重新加载
    let project_name = main
        .selected_project
        .and_then(|pi| main.projects.get(pi))
        .map(|p| p.project.name.clone());
    if main.target_editor.bound_project != project_name {
        main.target_editor.bound_project = project_name;
        main.target_editor.selected = None;
        main.target_editor.unsaved = false;
        main.target_editor.test_rx = None;
        main.target_editor.test_result = None;
        main.target_editor.seen_fp = None;
        main.target_editor.password_buf.clear();
    }
    // 回收连接测试结果：载荷带发起目标名，切换目标后迟到的结果直接丢弃
    // （否则渲染到新目标名下，指纹还会被一键登记进错误的目标）
    if let Some(rx) = &main.target_editor.test_rx {
        match rx.try_recv() {
            Ok((origin, Ok(line))) => {
                if main.target_editor.selected.as_deref() == Some(origin.as_str()) {
                    main.target_editor.test_result = Some((true, line));
                    main.target_editor.seen_fp = None;
                }
                main.target_editor.test_rx = None;
            }
            Ok((origin, Err(e))) => {
                if main.target_editor.selected.as_deref() == Some(origin.as_str()) {
                    // TOFU 场景提取服务器指纹，供「📌 一键登记指纹」回填
                    main.target_editor.seen_fp =
                        crate::transport::putty::extract_fingerprint(&e);
                    main.target_editor.test_result = Some((false, e));
                }
                main.target_editor.test_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                main.target_editor.test_rx = None;
            }
        }
    }
    // 回收本机信息采集结果
    if let Some(rx) = &main.target_editor.local_info_rx {
        if let Ok(info) = rx.try_recv() {
            main.target_editor.local_info = Some(info);
            main.target_editor.local_info_rx = None;
        }
    }
    // 回收「重新探测系统工具」结果：tools.yaml 已被后台更新，刷新内存副本
    if let Some(rx) = &main.target_editor.redetect_rx {
        match rx.try_recv() {
            Ok(Ok(msg)) => {
                main.status_msg = Some(msg);
                main.target_editor.redetect_rx = None;
                main.tools = crate::config::load_tools().map(|t| t.tools).unwrap_or_default();
            }
            Ok(Err(e)) => {
                main.status_msg = Some(format!("⚠ {e}"));
                main.target_editor.redetect_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                main.target_editor.redetect_rx = None;
            }
        }
    }

    let has_project = main.selected_project.is_some();

    // 未选中时默认选中一个目标：优先 local，其次按名称排最前的，省得每次手动点
    if has_project && main.target_editor.selected.is_none() {
        let names: Vec<String> = scope_map_ref(main)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        let pick = names
            .iter()
            .find(|n| n.as_str() == "local")
            .cloned()
            .or_else(|| names.iter().min().cloned());
        if let Some(name) = pick {
            load_buffers(main, &name);
            main.target_editor.selected = Some(name);
        }
    }

    let mut open = main.target_editor.open;
    if open {
        crate::ui::modal_backdrop(ctx, "mask_targets");
    }
    crate::ui::centered_window(egui::Window::new("🎯 目标管理"), ctx)
    .collapsible(false)
        .open(&mut open)
        .order(egui::Order::Foreground)
        .default_width(720.0)
        .default_height(560.0)
        .show(ctx, |ui| {
            // 标题带出当前项目（目标随项目走，不同项目的同名目标可以是不同机器）
            let project_label = main
                .selected_project
                .and_then(|pi| main.projects.get(pi))
                .map(|p| p.project.name.clone())
                .unwrap_or_default();
            // 长项目名截断 + 悬停看全：标题不截断会把窗口撑宽
            if project_label.is_empty() {
                ui.heading("执行目标");
            } else {
                let shown = crate::ui::truncate_label(&project_label, 20);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("执行目标（当前项目：{shown}）")).heading(),
                    )
                    .truncate(),
                )
                .on_hover_text(&project_label);
            }
            ui.colored_label(
                Color32::from_rgb(230, 180, 80),
                "⚠ 本窗口编辑的是内存副本：如果你手动修改过 project.yaml，\
                 请先点工具栏 ⟳ 重新加载再打开本窗口，否则「保存」会用旧内容覆盖你的手改。",
            );
            ui.weak(
                "目标 = 命令在哪台机器执行：SSH（远端 Linux）、Kubernetes（kubectl 在发版机本机运行，\
                 经 kubeconfig 连接远端集群）或 local（本机，每个项目自带、固定存在不可删）。\
                 定义保存在**当前项目**的 project.yaml 里——不同项目的 prod 可以是不同服务器；\
                 流程的「目标」下拉读取本项目这份配置。",
            );
            ui.add_space(4.0);

            if has_project {
                target_list_and_form(ui, main);
            } else {
                ui.weak("请先在左侧选择一个项目。");
            }
        });
    main.target_editor.open = open;

    if main.target_editor.test_rx.is_some()
        || main.target_editor.local_info_rx.is_some()
        || main.target_editor.redetect_rx.is_some()
    {
        ctx.request_repaint_after(std::time::Duration::from_millis(150));
    }
}

// ---------------------------------------------------------------------------
// 目标列表 + 表单
// ---------------------------------------------------------------------------

fn target_list_and_form(ui: &mut egui::Ui, main: &mut MainState) {
    let mut names: Vec<String> = scope_map_ref(main)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    // local（本机）固定排第一，其余按名称排
    names.sort_by_key(|n| (n != "local", n.clone()));

    // 2:8 布局：左边只是目标名清单，1:1 均分浪费一半宽度、右边表单内容挤不下。
    // 必须用 allocate_ui_with_layout 显式传 top_down 布局：allocate_ui 会继承
    // 外层 ui.horizontal 的横向布局（egui 0.37），列表被横排成一行、还因垂直
    // 居中悬在半空——「目标管理整个乱掉」的主因之一
    let total = ui.available_width();
    let spacing = ui.spacing().item_spacing.x;
    let left_w = 200.0_f32.min((total - spacing) * 0.35).max(140.0);
    let right_w = (total - spacing - left_w).max(240.0);
    let col_h = 280.0;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(left_w, col_h),
            egui::Layout::top_down_justified(egui::Align::LEFT),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("target_list")
                    .max_height(col_h)
                    .show(ui, |ui| {
                        for name in &names {
                            let sel =
                                main.target_editor.selected.as_deref() == Some(name.as_str());
                            // 跳板目标小标记：列表一眼区分「直连」与「经宿主机中转」
                            let via_jump = scope_map_ref(main)
                                .and_then(|m| m.get(name))
                                .map(|t| {
                                    matches!(&t.target_type, TargetType::Ssh { jump: Some(_), .. })
                                })
                                .unwrap_or(false);
                            // 目标名截断 + 悬停看全：超长名字会把列表列撑宽、把右侧表单顶出窗口
                            let mut shown = crate::ui::truncate_label(name, 14).to_string();
                            if via_jump {
                                shown.push_str(" 🌐");
                            }
                            // selectable_label 无截断能力（内容超宽会反过来撑大
                            // allocate_ui 的分配），用 Button::selectable + truncate：
                            // 超出列宽自动省略，列宽恒定
                            let resp = ui
                                .add(egui::Button::selectable(sel, shown).truncate())
                                .on_hover_text(if via_jump {
                                    format!("{name}\n🌐 经跳板机连接（宿主机中转）")
                                } else {
                                    name.clone()
                                });
                            if resp.clicked() {
                                main.target_editor.selected = Some(name.clone());
                                load_buffers(main, name);
                                main.target_editor.test_result = None;
                            }
                        }
                        if names.is_empty() {
                            ui.weak("（空，点下方「＋ 添加」）");
                        }
                    });
            },
        );
        ui.allocate_ui_with_layout(
            egui::vec2(right_w, col_h),
            egui::Layout::top_down_justified(egui::Align::LEFT),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("target_form")
                    .max_height(col_h)
                    .show(ui, |ui| {
                        edit_form(ui, main);
                    });
            },
        );
    });

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if ui.button(crate::ui::labels::BTN_ADD).clicked() {
            let mut n = 1;
            let mut name = format!("new-target-{n}");
            while scope_map_ref(main).map(|m| m.contains_key(&name)).unwrap_or(false) {
                n += 1;
                name = format!("new-target-{n}");
            }
            if let Some(map) = scope_map_mut(main) {
                map.insert(
                    name.clone(),
                    Target {
                        name: name.clone(),
                        target_type: TargetType::Ssh {
                            host: String::new(),
                            port: 22,
                            user: String::new(),
                        auth: AuthMethod::Password { encrypted: String::new() },
                        host_key: None,
                        jump: None,
                        },
                        // v0.5 §5.2：新建目标默认 russh 传输（免安装 PuTTY 套件）
                        transport: Some(crate::models::TransportKind::Russh),
                        work_root: None,
                        env: Default::default(),
                        cred_key: None,
                    },
                );
            }
            main.target_editor.selected = Some(name.clone());
            load_buffers(main, &name);
            main.target_editor.unsaved = true;
        }
        if ui.button(crate::ui::labels::BTN_DELETE).clicked() {
            if let Some(name) = main.target_editor.selected.take() {
                // local 是每个项目自带的本机目标（流程 target: local 依赖它）：
                // 误删后 UI 无法重建（添加只出 SSH/K8s），直接拒绝
                if name == "local" {
                    main.target_editor.selected = Some(name);
                    main.status_msg = Some("⚠ local（本机）是固定目标，不可删除".to_string());
                } else {
                    // 引用检查：仍有流程引用时只提醒、不清除引用——
                    // 静默回退（None = 本地执行）会让发布步骤跑错机器，宁可运行/预览时明确报错
                    let referencing: Vec<String> = main
                        .selected_project
                        .and_then(|pi| main.projects.get(pi))
                        .map(|entry| {
                            entry
                                .jobs
                                .iter()
                                .filter(|je| {
                                    je.job.target.as_deref() == Some(name.as_str())
                                        || je.job.steps.iter().any(|s| {
                                            s.target.as_deref() == Some(name.as_str())
                                        })
                                })
                                .map(|je| je.job.name.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(map) = scope_map_mut(main) {
                        map.remove(&name);
                    }
                    crate::secrets::delete_password(&cred_key_for(main, &name));
                    // 跳板机密码键同步清理（键不存在时无害）
                    crate::secrets::delete_password(&jump_cred_key_for(main, &name));
                    main.target_editor.unsaved = true;
                    if !referencing.is_empty() {
                        main.status_msg = Some(format!(
                            "⚠ 目标「{name}」已删除，但仍有流程引用它（预览/运行会报「目标未定义」）：{}",
                            referencing.join("、")
                        ));
                    }
                }
            }
        }
        let testing = main.target_editor.test_rx.is_some();
        // 连接测试只有 SSH 目标有意义：非 SSH 直接 disabled（此前点击会弹错误文案，
        // 用户不知道按钮为什么在那里）
        let selected_is_ssh = main
            .target_editor
            .selected
            .as_deref()
            .and_then(|n| scope_map_ref(main).and_then(|m| m.get(n)))
            .map(|t| matches!(t.target_type, TargetType::Ssh { .. }))
            .unwrap_or(false);
        let test_tip = if selected_is_ssh {
            "SSH 连接测试 + 服务器体检：CPU / 内存 / 磁盘 / 负载（8 秒超时）。\n\
             直接用当前表单值测试（无需先保存）；密码栏已输入未保存的密码也会参与本次测试"
        } else {
            "仅 SSH 目标支持连接测试（Kubernetes / 本地目标没有可测的 SSH 连接）"
        };
        if ui
            .add_enabled(!testing && selected_is_ssh, egui::Button::new("🔌 测试连接"))
            .on_hover_text(test_tip)
            .clicked()
        {
            start_test(main);
        }
        if testing {
            ui.add(egui::Spinner::new().size(14.0));
            ui.weak("测试中…");
        }
        // 运行中禁改盘（引擎正按路径读写 project.yaml）：工具栏入口已禁用，
        // 这里兜住 watch 自动重跑在窗口开着时启动运行的情况（同 💾 保存守卫）
        if ui
            .add_enabled(!main.run_active(), egui::Button::new(crate::ui::labels::BTN_SAVE_PROJECT_YAML))
            .on_hover_text(if main.run_active() {
                crate::ui::labels::HINT_RUN_PAUSE_SAVE
            } else {
                "保存当前项目的目标配置"
            })
            .clicked()
        {
            let result = match main.selected_project {
                Some(pi) => {
                    let entry = &main.projects[pi];
                    crate::storage::files::save_yaml(
                        &entry.dir.join("project.yaml"),
                        &entry.project,
                    )
                }
                None => Err(anyhow::anyhow!("需要先在左侧选择项目")),
            };
            match result {
                Ok(()) => {
                    main.target_editor.unsaved = false;
                    main.status_msg = Some("目标配置已保存 ✅".to_string());
                }
                Err(e) => main.status_msg = Some(format!("保存失败: {e}")),
            }
        }
        if main.target_editor.unsaved {
            ui.colored_label(Color32::from_rgb(230, 180, 80), crate::ui::labels::HINT_UNSAVED);
        }
    });

    if let Some((ok, msg)) = &main.target_editor.test_result {
        let color = if *ok {
            Color32::from_rgb(120, 200, 120)
        } else {
            Color32::from_rgb(230, 110, 110)
        };
        let icon = if *ok { "✅" } else { "❌" };
        // 等宽字体：磁盘/内存列对齐（体检信息为多行）；
        // selectable：指纹等关键信息可直接选中复制，避免手抄 43 位出错
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!("{icon} {msg}"))
                    .monospace()
                    .color(color),
            )
            .selectable(true),
        );
        if !ok && (msg.contains("host key") || main.target_editor.seen_fp.is_some()) {
            // TOFU：从错误输出提取到指纹 → 给一键回填（拖选复制 43 位串太费劲）。
            // 错误归属分流：跳板机前缀 = 指纹属于跳板机（russh.rs connect_and_auth
            // 的文案约定，前缀写死在那两处，改文案需同步这里），回填 jump.host_key；
            // 其余 = 指纹属于目标本身，回填 host_key（VM 经跳板连接时文案不带前缀）
            let from_jump = msg.starts_with("跳板机");
            let fp = main.target_editor.seen_fp.clone();
            if let Some(fp) = fp {
                ui.horizontal(|ui| {
                    let name = main.target_editor.selected.clone().unwrap_or_default();
                    let (btn, tip) = if from_jump {
                        (
                            "📌 登记跳板机指纹",
                            format!("把 {fp} 写入跳板机的「主机键指纹」字段（TOFU 信任登记）"),
                        )
                    } else {
                        (
                            "📌 一键登记指纹",
                            format!("把 {fp} 写入「主机键指纹」字段（TOFU 信任登记）"),
                        )
                    };
                    if ui.button(btn).on_hover_text(tip).clicked() {
                        // 结果带发起目标名（show 顶部已过滤迟到结果），这里再核
                        // 一次当前选中仍是同一目标，防登记进别的目标的字段
                        if main.target_editor.selected.as_deref() == Some(name.as_str()) {
                            if let Some(t) = scope_map_mut(main).and_then(|m| m.get_mut(&name)) {
                                if let TargetType::Ssh { host_key, jump, .. } = &mut t.target_type {
                                    if from_jump {
                                        if let Some(j) = jump {
                                            j.host_key = Some(fp.clone());
                                        }
                                    } else {
                                        *host_key = Some(fp.clone());
                                    }
                                }
                            }
                            main.target_editor.seen_fp = None;
                            main.target_editor.unsaved = true;
                            main.status_msg = Some(if from_jump {
                                "📌 指纹已回填到跳板机的「主机键指纹」——点「💾 保存」落盘，\
                                 再点「🔌 测试连接」验证"
                                    .to_string()
                            } else {
                                "📌 指纹已回填到「主机键指纹」——点「💾 保存」落盘，\
                                 再点「🔌 测试连接」验证"
                                    .to_string()
                            });
                        }
                    }
                    ui.weak(format!("服务器指纹：{fp}"));
                });
            } else {
                ui.weak("提示：把连接测试输出中的 SHA256 指纹（可选中复制）填入「主机键指纹」字段即可信任（TOFU）。");
            }
        }
    }
}

fn edit_form(ui: &mut egui::Ui, main: &mut MainState) {
    let Some(selected) = main.target_editor.selected.clone() else {
        ui.weak("← 选择或添加一个目标");
        return;
    };
    if !scope_map_ref(main).map(|m| m.contains_key(&selected)).unwrap_or(false) {
        main.target_editor.selected = None;
        return;
    }

    // local 目标 = 本机展示位（系统信息 + 工具链清单），不是配置表单
    let is_local = scope_map_ref(main)
        .and_then(|m| m.get(&selected))
        .map(|t| matches!(t.target_type, TargetType::Local))
        .unwrap_or(false);
    if is_local {
        local_machine_panel(ui, main);
        return;
    }

    // 凭据键提前计算（grid 内的密码保存要用，而 target 的可变借用会持续整个 grid）
    let cred_key = cred_key_for(main, &selected);

    // 重命名放在取 map 可变借用之后会失效，这里先收集、表单结束后统一应用
    let mut rename_to: Option<String> = None;

    // 限制列宽让长提示文字在单元格内换行：默认 Grid 文本不换行，提示文字会把
    // 第 1 列撑到几百 px，把同行更靠右的控件推出可视区
    let form_width = ui.available_width();
    egui::Grid::new("target_form_grid")
        .num_columns(2)
        .spacing([10.0, 4.0])
        .max_col_width(form_width)
        .show(ui, |ui| {
            ui.label("名称:");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut main.target_editor.name_buf)
                        .desired_width(150.0),
                );
                if ui.small_button("重命名").clicked() {
                    let new = main.target_editor.name_buf.trim().to_string();
                    let exists = scope_map_ref(main)
                        .map(|m| m.contains_key(&new))
                        .unwrap_or(true);
                    if !new.is_empty() && new != selected && !exists {
                        rename_to = Some(new);
                    }
                }
            });
            ui.end_row();

            // 按作用域取目标的可变借用：match 内联以保持字段级借用，
            // 避免辅助函数把整个 &mut MainState 的生命周期带进来
            let target = main
                .selected_project
                .and_then(|pi| main.projects.get_mut(pi))
                .and_then(|p| p.project.targets.get_mut(&selected));
            let Some(target) = target else {
                return;
            };

            ui.label("类型:");
            let k_idx = main.target_editor.kind_idx;
            let mut new_k = k_idx;
            egui::ComboBox::from_id_salt("target_kind_combo")
                .selected_text(KINDS[k_idx])
                .width(220.0)
                .show_ui(ui, |ui| {
                    for (i, label) in KINDS.iter().enumerate() {
                        ui.selectable_value(&mut new_k, i, *label);
                    }
                });
            if new_k != k_idx {
                main.target_editor.kind_idx = new_k;
                apply_kind_to(target, new_k);
                if new_k == 0 {
                    main.target_editor.auth_idx = 1; // 切到 SSH 默认密码认证
                }
                // 跳板缓冲随类型切换重置（apply_kind_to 会把 jump 清成 None）
                main.target_editor.jump_auth_idx = 1;
                main.target_editor.jump_password_buf.clear();
                main.target_editor.unsaved = true;
            }
            ui.end_row();

            match &mut target.target_type {
                TargetType::Ssh { host, port, user, auth, .. } => {
                    ui.label("主机:");
                    if text_row(ui, host, 220.0) {
                        main.target_editor.unsaved = true;
                    }
                    ui.end_row();

                    ui.label("端口:");
                    if ui
                        .add(egui::DragValue::new(port).clip_text(true).range(1..=65535))
                        .changed()
                    {
                        main.target_editor.unsaved = true;
                    }
                    ui.end_row();

                    ui.label("用户名:");
                    if text_row(ui, user, 180.0) {
                        main.target_editor.unsaved = true;
                    }
                    ui.end_row();

                    ui.label("认证:");
                    let a_idx = main.target_editor.auth_idx;
                    let mut new_a = a_idx;
                    egui::ComboBox::from_id_salt("auth_combo")
                        .selected_text(AUTHS[a_idx])
                        .width(200.0)
                        .show_ui(ui, |ui| {
                            for (i, label) in AUTHS.iter().enumerate() {
                                ui.selectable_value(&mut new_a, i, *label);
                            }
                        });
                    if new_a != a_idx {
                        main.target_editor.auth_idx = new_a;
                        *auth = auth_from_index(new_a);
                        main.target_editor.unsaved = true;
                    }
                    ui.end_row();

                    match auth {
                        AuthMethod::Key { path } => {
                            ui.label("私钥路径:");
                            if text_row(ui, path, 260.0) {
                                main.target_editor.unsaved = true;
                            }
                            ui.end_row();
                        }
                        AuthMethod::Password { .. } => {
                            ui.label("密码:");
                            ui.horizontal(|ui| {
                                // 固定宽度：Grid 测量期单元格内 available_width 是
                                // 未约束的（会取到父级剩余全宽），按它算宽会把窗口
                                // 撑到比屏幕还宽——「整个乱掉」的另一主因
                                let resp = ui.add(
                                    egui::TextEdit::singleline(
                                        &mut main.target_editor.password_buf,
                                    )
                                    .password(true)
                                    .desired_width(180.0),
                                );
                                if resp.changed() {
                                    main.target_editor.unsaved = true;
                                }
                                if ui.small_button("保存密码").clicked()
                                    && !main.target_editor.password_buf.trim().is_empty()
                                {
                                    // 与克隆向导同理：egui 单行框粘贴时换行被替换成
                                    // 空格，不裁剪会把"密码+空格"存进凭据库导致认证失败
                                    match crate::secrets::set_password(
                                        &cred_key,
                                        main.target_editor.password_buf.trim(),
                                    ) {
                                        Ok(()) => {
                                            main.target_editor.password_saved = true;
                                            main.target_editor.password_buf.clear();
                                            main.status_msg = Some(format!(
                                                "密码已存入 Windows Credential Manager（键: {cred_key}）✅"
                                            ));
                                        }
                                        Err(e) => {
                                            main.status_msg =
                                                Some(format!("保存密码失败: {e}"));
                                        }
                                    }
                                }
                            });
                            ui.end_row();
                            ui.label("");
                            ui.colored_label(
                                if main.target_editor.password_saved {
                                    Color32::from_rgb(120, 200, 120)
                                } else {
                                    Color32::from_rgb(230, 180, 80)
                                },
                                if main.target_editor.password_saved {
                                    "✅ 已存入系统凭据管理器（不会写入配置文件）"
                                } else {
                                    "⚠ 尚未保存密码，输入后点「保存密码」"
                                },
                            );
                            ui.end_row();
                        }
                        _ => {
                            ui.label("");
                            ui.weak("该方式不需要额外配置（pageant / 免密）");
                            ui.end_row();
                        }
                    }
                }
                TargetType::Kubernetes { kubeconfig, context, namespace, registry } => {
                    ui.label("kubeconfig:");
                    // 固定宽度（同上：Grid 单元格里 available_width 未约束，会撑爆窗口）
                    if text_row(ui, kubeconfig, 360.0) {
                        main.target_editor.unsaved = true;
                    }
                    ui.end_row();
                    if crate::ui::option_text_row(ui, "context:", context, 180.0) {
                        main.target_editor.unsaved = true;
                    }
                    if crate::ui::option_text_row(ui, "namespace:", namespace, 180.0) {
                        main.target_editor.unsaved = true;
                    }
                    if crate::ui::option_text_row(ui, "registry:", registry, 220.0) {
                        main.target_editor.unsaved = true;
                    }
                    ui.label("");
                    ui.weak(
                        "kubectl 作为客户端工具在发版机本机执行（与 git / mvn 同类），\
                         经 kubeconfig 连接远端集群——本机装好 kubectl + 本文件指向哪个集群，\
                         k8s-apply 步骤就操作哪个集群；运行时引擎自动注入 KUBECONFIG 环境变量",
                    );
                    ui.end_row();
                }
                TargetType::Local => {
                    ui.label("");
                    ui.weak("本地执行，无需配置");
                    ui.end_row();
                }
            }

            if matches!(target.target_type, TargetType::Ssh { .. }) {
                // 传输实现（v0.5 §5.2 换防）：russh 默认 / putty 兜底。
                // 选择器恒为下拉框（此前套件缺失时收起成静态文本，切到 russh 的瞬间
                // 下拉框"变成文字"，看起来像控件坏了）：putty 未安装时仅把 putty
                // 选项禁用并标注，russh 永远可选，控件形态稳定不跳变。
                let putty_found = crate::transport::putty::detect_putty_tools().found;
                ui.label("传输:");
                let t_idx = main.target_editor.transport_idx;
                let mut new_t = t_idx;
                // 借用常量，不再每帧 to_string 分配
                let labels: [&str; 2] = if putty_found {
                    TRANSPORTS
                } else {
                    ["russh（内置，默认）", "putty（⚠ 未检测到套件）"]
                };
                egui::ComboBox::from_id_salt("transport_combo")
                    .selected_text(labels[t_idx])
                    .width(220.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut new_t, 0, labels[0]);
                        ui.add_enabled_ui(putty_found, |ui| {
                            ui.selectable_value(&mut new_t, 1, labels[1]);
                        });
                    });
                if new_t != t_idx {
                    main.target_editor.transport_idx = new_t;
                    target.transport = Some(match new_t {
                        0 => TransportKind::Russh,
                        _ => TransportKind::Putty,
                    });
                    main.target_editor.transport_was_unset = false;
                    main.target_editor.unsaved = true;
                }
                ui.end_row();
                if !putty_found {
                    ui.label("");
                    ui.weak(
                        "本机未检测到 PuTTY 套件：putty 选项不可选，执行一律按 russh；\
                         需要兜底请先安装 PuTTY（⚙ 设置 → 🔧 工具管理 → putty 可指定目录）",
                    );
                    ui.end_row();
                }
                if main.target_editor.transport_was_unset {
                    ui.label("");
                    ui.weak(
                        "旧配置未指定传输，此前按 putty 执行（行为与升级前一致）；\
                         建议切 russh（内置）免装 PuTTY 套件",
                    );
                    ui.end_row();
                }

                // 注意：一行只能占 Grid 的两格（label + 值控件）。此前在外面多加了
                // 「远端根目录:」label，把值控件挤到第 2 列、推出可视区（点 ＋ 后
                // 输入框只露一半），现在 label 直接由 option_text_row 渲染
                if crate::ui::option_text_row(ui, "远端根目录:", &mut target.work_root, 220.0) {
                    main.target_editor.unsaved = true;
                }
                ui.label("");
                ui.weak("upload 的相对路径会拼在该目录之后（绝对路径 / 开头则原样）");
                ui.end_row();

                ui.label("主机键指纹:");
                if let TargetType::Ssh { host_key, .. } = &mut target.target_type {
                    // 固定宽度（同上：Grid 单元格里 available_width 未约束）。
                    // 用本地缓冲渲染：get_or_insert_default() 会让"看过一眼"的
                    // 目标落盘 host_key: ''（持久 YAML 噪声）——仅用户真的输入
                    // 非空内容才回写字段
                    let mut buf = host_key.clone().unwrap_or_default();
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut buf)
                            .desired_width(360.0)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("SHA256:...（连接测试失败时输出会给出，复制填入）"),
                    );
                    if resp.changed() {
                        let trimmed = buf.trim().to_string();
                        *host_key = (!trimmed.is_empty()).then_some(trimmed);
                        main.target_editor.unsaved = true;
                    }
                }
                ui.end_row();

                // 跳板机折叠区（仅 SSH）：目标不可直连时经宿主机中转 SSH。
                // Grid 内一行两格：首格留空，折叠头与字段体收在第二格。
                // 参数按不相交字段拆开传（target 借自 main.projects，整拿
                // &mut MainState 会撞可变借用；status_msg/target_editor 是不同字段）
                ui.label("");
                jump_section(
                    ui,
                    &mut main.target_editor,
                    &mut main.status_msg,
                    target,
                    &selected,
                    &cred_key,
                );
                ui.end_row();
            }
        });

    if let Some(new) = rename_to {
        if let Some(map) = scope_map_mut(main) {
            let mut target = map.remove(&selected).expect("checked above");
            target.name = new.clone();
            map.insert(new.clone(), target);
        }
        // 重命名后同步凭据键（读取失败只跳过迁移，不阻断改名）
        let old_key = cred_key_for(main, &selected);
        let new_key = cred_key_for(main, &new);
        if let Ok(Some(pwd)) = crate::secrets::get_password(&old_key) {
            let _ = crate::secrets::set_password(&new_key, &pwd);
            crate::secrets::delete_password(&old_key);
        }
        // 跳板机密码键同步迁移（{旧键}/jump → {新键}/jump）
        let old_jump_key = format!("{old_key}/jump");
        let new_jump_key = format!("{new_key}/jump");
        if let Ok(Some(pwd)) = crate::secrets::get_password(&old_jump_key) {
            let _ = crate::secrets::set_password(&new_jump_key, &pwd);
            crate::secrets::delete_password(&old_jump_key);
        }
        // 引用同步：job.target / step.target 指向旧名的一并改掉，
        // 否则流程运行时报「目标未定义」（凭据与引用都迁，语义才完整）
        if let Some(pi) = main.selected_project {
            let mut job_updates: Vec<(std::path::PathBuf, crate::models::Job)> = Vec::new();
            {
                let entry = &mut main.projects[pi];
                for je in &mut entry.jobs {
                    let mut changed = false;
                    if je.job.target.as_deref() == Some(selected.as_str()) {
                        je.job.target = Some(new.clone());
                        changed = true;
                    }
                    for s in &mut je.job.steps {
                        if s.target.as_deref() == Some(selected.as_str()) {
                            s.target = Some(new.clone());
                            changed = true;
                        }
                    }
                    if changed {
                        job_updates.push((je.path.clone(), je.job.clone()));
                    }
                }
            }
            for (path, job) in &job_updates {
                if let Err(e) = crate::storage::files::save_yaml(path, job) {
                    main.status_msg =
                        Some(format!("目标改名同步流程失败（{}）: {e}", path.display()));
                }
            }
            if !job_updates.is_empty() {
                // 同步把流程 yaml（含流程编辑器里未保存的改动）一并落盘了：
                // 以这些内容为新基线，否则未保存指示会一直亮着指向已落盘的状态
                let fp = crate::app::config_fingerprint(
                    &main.projects[pi].project,
                    main.projects[pi].jobs.get(main.selected_job.unwrap_or(0)).map(|j| &j.job),
                );
                main.dirty_baseline = Some((
                    main.projects[pi].project.name.clone(),
                    main.projects[pi]
                        .jobs
                        .get(main.selected_job.unwrap_or(0))
                        .map(|j| j.job.name.clone())
                        .unwrap_or_default(),
                    fp,
                ));
                main.dirty_last_probe = None;
                let names = job_updates
                    .iter()
                    .map(|(_, j)| j.name.clone())
                    .collect::<Vec<_>>()
                    .join("、");
                main.status_msg = Some(format!(
                    "已同步 {} 个流程的目标引用: {names}",
                    job_updates.len()
                ));
            }
        }
        main.target_editor.selected = Some(new);
        main.target_editor.unsaved = true;
    }
}

/// 跳板机（jump host）折叠区：目标不可直连（如 KVM 宿主机里的 NAT 虚拟机）时，
/// 经由可达的宿主机中转 SSH（SSH ProxyJump 语义，单级）。仅 russh 传输支持；
/// jump.host 填「宿主机上可见」的 VM 地址（virbr0 内网 IP），跳板密码存
/// 凭据管理器，键 = cred_key + /jump（{项目}/{目标}/jump）。
/// editor/status_msg/target 按不相交字段拆开传（target 借自 main.projects）。
fn jump_section(
    ui: &mut egui::Ui,
    editor: &mut TargetEditorState,
    status_msg: &mut Option<String>,
    target: &mut Target,
    name: &str,
    cred_key: &str,
) {
    // putty 传输不支持跳板（transport 缺省 = 兼容 putty）：开关照常可配，
    // 行内提示 + 运行时在拼参咽喉一处拒绝（build_ssh_args_with）
    let via_putty = crate::transport::effective_transport(target) == TransportKind::Putty;
    let TargetType::Ssh { jump, .. } = &mut target.target_type else {
        return;
    };
    let jump_cred_key = format!("{cred_key}/jump");
    let header = match jump {
        Some(j) if !j.host.trim().is_empty() => {
            format!("🌐 跳板机（经 {}:{}）", j.host, j.port)
        }
        Some(_) => "🌐 跳板机（未填主机）".to_string(),
        None => "🌐 跳板机（未启用）".to_string(),
    };
    let mut remove_jump = false;
    egui::CollapsingHeader::new(header)
        .icon(crate::ui::chevron_icon)
        .id_salt(format!("jump_section_{name}"))
        .default_open(jump.is_some())
        .show(ui, |ui| {
            let Some(j) = jump else {
                // 未启用：一行入口按钮（＋ 添加式——checkbox 勾选后字段若藏在
                // 收起的折叠头里反而更难发现）
                if ui
                    .small_button("🌐 经由跳板机连接…")
                    .on_hover_text(
                        "目标不可直连时经宿主机中转 SSH（KVM 宿主机里的 NAT 虚拟机等场景）",
                    )
                    .clicked()
                {
                    *jump = Some(JumpConfig::default());
                    editor.unsaved = true;
                }
                return;
            };
            if via_putty {
                ui.colored_label(
                    Color32::from_rgb(230, 180, 80),
                    "⚠ putty 传输暂不支持跳板：请把「传输」切换为 russh，否则运行/测试直接报错",
                );
            }
            egui::Grid::new("jump_form_grid")
                .num_columns(2)
                .spacing([10.0, 4.0])
                .max_col_width(ui.available_width().max(360.0))
                .show(ui, |ui| {
                    ui.label("跳板主机:");
                    // 固定宽度（Grid 单元格里 available_width 未约束，会撑爆窗口）
                    if text_row(ui, &mut j.host, 220.0) {
                        editor.unsaved = true;
                    }
                    ui.end_row();

                    ui.label("跳板端口:");
                    if ui
                        .add(
                            egui::DragValue::new(&mut j.port)
                                .clip_text(true)
                                .range(1..=65535),
                        )
                        .changed()
                    {
                        editor.unsaved = true;
                    }
                    ui.end_row();

                    ui.label("跳板用户名:");
                    if text_row(ui, &mut j.user, 180.0) {
                        editor.unsaved = true;
                    }
                    ui.end_row();

                    ui.label("跳板认证:");
                    let a_idx = editor.jump_auth_idx;
                    let mut new_a = a_idx;
                    egui::ComboBox::from_id_salt("jump_auth_combo")
                        .selected_text(AUTHS[a_idx])
                        .width(200.0)
                        .show_ui(ui, |ui| {
                            for (i, label) in AUTHS.iter().enumerate() {
                                ui.selectable_value(&mut new_a, i, *label);
                            }
                        });
                    if new_a != a_idx {
                        editor.jump_auth_idx = new_a;
                        j.auth = auth_from_index(new_a);
                        editor.unsaved = true;
                    }
                    ui.end_row();

                    match &mut j.auth {
                        AuthMethod::Key { path } => {
                            ui.label("跳板私钥路径:");
                            if text_row(ui, path, 260.0) {
                                editor.unsaved = true;
                            }
                            ui.end_row();
                        }
                        AuthMethod::Password { .. } => {
                            ui.label("跳板密码:");
                            ui.horizontal(|ui| {
                                // 固定宽度（同主目标密码行：Grid 单元格里
                                // available_width 未约束，会撑爆窗口）
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut editor.jump_password_buf)
                                        .password(true)
                                        .desired_width(180.0),
                                );
                                if resp.changed() {
                                    editor.unsaved = true;
                                }
                                if ui.small_button("保存密码").clicked()
                                    && !editor.jump_password_buf.trim().is_empty()
                                {
                                    // 与主目标密码同理：粘贴换行变空格必须 trim
                                    match crate::secrets::set_password(
                                        &jump_cred_key,
                                        editor.jump_password_buf.trim(),
                                    ) {
                                        Ok(()) => {
                                            editor.jump_password_saved = true;
                                            editor.jump_password_buf.clear();
                                            *status_msg = Some(format!(
                                                "跳板机密码已存入 Windows Credential Manager（键: {jump_cred_key}）✅"
                                            ));
                                        }
                                        Err(e) => {
                                            *status_msg = Some(format!("保存密码失败: {e}"));
                                        }
                                    }
                                }
                            });
                            ui.end_row();
                            ui.label("");
                            ui.colored_label(
                                if editor.jump_password_saved {
                                    Color32::from_rgb(120, 200, 120)
                                } else {
                                    Color32::from_rgb(230, 180, 80)
                                },
                                if editor.jump_password_saved {
                                    "✅ 已存入系统凭据管理器（不会写入配置文件）"
                                } else {
                                    "⚠ 尚未保存跳板机密码，输入后点「保存密码」"
                                },
                            );
                            ui.end_row();
                        }
                        _ => {
                            ui.label("");
                            ui.weak("该方式不需要额外配置（pageant / 免密）");
                            ui.end_row();
                        }
                    }

                    ui.label("跳板主机键指纹:");
                    {
                        // 本地缓冲渲染：仅非空才回写，避免空串落盘（同目标指纹行惯例）
                        let mut buf = j.host_key.clone().unwrap_or_default();
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut buf)
                                .desired_width(360.0)
                                .font(egui::TextStyle::Monospace)
                                .hint_text(
                                    "SHA256:...（测试失败输出带「跳板机」前缀时，指纹属于跳板）",
                                ),
                        );
                        if resp.changed() {
                            let trimmed = buf.trim().to_string();
                            j.host_key = (!trimmed.is_empty()).then_some(trimmed);
                            editor.unsaved = true;
                        }
                    }
                    ui.end_row();

                    ui.label("");
                    ui.horizontal(|ui| {
                        if ui.small_button("移除跳板机").clicked() {
                            remove_jump = true;
                        }
                    });
                    ui.end_row();

                    ui.label("");
                    ui.weak(
                        "jump.host 填宿主机上可见的 VM 地址（如 virbr0 的 192.168.122.x）；\
                         连接测试会先连跳板再测目标",
                    );
                    ui.end_row();
                });
        });
    if remove_jump {
        // 折叠体借用已结束，这里统一应用移除
        let TargetType::Ssh { jump, .. } = &mut target.target_type else {
            return;
        };
        *jump = None;
        editor.jump_password_buf.clear();
        editor.unsaved = true;
    }
}

fn apply_kind_to(target: &mut Target, kind_idx: usize) {
    target.target_type = match kind_idx {
        0 => TargetType::Ssh {
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: AuthMethod::Password { encrypted: String::new() },
            host_key: None,
            jump: None,
        },
        1 => TargetType::Kubernetes {
            kubeconfig: String::new(),
            context: None,
            namespace: None,
            registry: None,
        },
        _ => TargetType::Local,
    };
}

fn auth_index(a: &AuthMethod) -> usize {
    match a {
        AuthMethod::Key { .. } => 0,
        AuthMethod::Password { .. } => 1,
        AuthMethod::Agent => 2,
        AuthMethod::None => 3,
    }
}

fn auth_from_index(i: usize) -> AuthMethod {
    match i {
        0 => AuthMethod::Key { path: String::new() },
        1 => AuthMethod::Password { encrypted: String::new() },
        2 => AuthMethod::Agent,
        _ => AuthMethod::None,
    }
}

/// local 目标的展示面板：本机系统信息 + 工具链清单 + 重新探测。
/// 与远端目标的「连接测试 + 服务器体检」对称——local 看本机，SSH 看远端。
fn local_machine_panel(ui: &mut egui::Ui, main: &mut MainState) {
    ui.heading("🖥 本机（local 目标）");
    ui.weak(
        "命令在本机执行，无需配置。这里展示发版机当前状态与工具链；\n\
         工具的新增/编辑在 ⚙ 设置，本面板只读 + 可重新探测。",
    );
    ui.add_space(6.0);

    // 本机信息：首次打开后台采集一次（含 ver 子进程，不在 UI 线程跑）
    if main.target_editor.local_info.is_none() && main.target_editor.local_info_rx.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        main.target_editor.local_info_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(crate::env_detect::local_system_info());
        });
    }
    if let Some(info) = &main.target_editor.local_info {
        egui::Grid::new("local_info_grid")
            .num_columns(2)
            .spacing([16.0, 4.0])
            .show(ui, |ui| {
                ui.label("主机名:");
                ui.monospace(&info.hostname);
                ui.end_row();
                ui.label("系统:");
                ui.monospace(format!("{} ({})", info.os, info.arch));
                ui.end_row();
                ui.label("CPU:");
                ui.monospace(format!("{} 逻辑核", info.cpu_cores));
                ui.end_row();
                ui.label("内存:");
                ui.monospace(format!(
                    "{:.1} GB 总量 / {:.1} GB 可用",
                    info.mem_total_mb as f64 / 1024.0,
                    info.mem_avail_mb as f64 / 1024.0
                ));
                ui.end_row();
            });
    } else {
        ui.spinner();
        ui.weak(" 正在采集本机信息…");
    }

    ui.add_space(8.0);
    ui.separator();
    ui.heading("🔧 工具链（tools.yaml）");
    ui.weak(
        "步骤里选择了工具时：该工具的 env 注入该步骤，其所在目录前置到 PATH，\n\
         命令里的裸名（java / mvn / node…）就会解析到这个工具的版本——选哪个用哪个。\n\
         下表版本是探测快照；每次运行引擎会对用到的工具自动自检并以现算值为准。\n\
         工具只影响发版机本机执行的步骤，SSH 远端步骤在远端 shell 执行。",
    );
    ui.add_space(4.0);

    let names: Vec<String> = {
        let mut v: Vec<String> = main.tools.keys().cloned().collect();
        v.sort();
        v
    };
    egui::ScrollArea::vertical()
        .id_salt("local_tools")
        .max_height(200.0)
        .show(ui, |ui| {
            egui::Grid::new("local_tools_grid")
                .num_columns(4)
                .spacing([12.0, 4.0])
                // 「命令 / 路径」列有 wrap，配 max_col_width 才会在面板内换行而不是把
                // 表格顶出窗口右缘（版本列另做字符截断）
                .max_col_width(280.0)
                .show(ui, |ui| {
                    ui.strong("工具");
                    ui.strong("版本");
                    ui.strong("来源");
                    ui.strong("命令 / 路径");
                    ui.end_row();
                    for n in &names {
                        let Some(t) = main.tools.get(n) else { continue };
                        ui.label(n);
                        // 版本串可能极长（如 mvn 带 commit hash），不截断会把后续列挤出
                        // 窗口右缘（Grid 列宽取最宽单元格）；截断展示 + 悬停看全量
                        let version = t.version.as_deref().unwrap_or("—");
                        let version_cell = if version.chars().count() > 26 {
                            let cut: String = version.chars().take(24).collect();
                            format!("{cut}…")
                        } else {
                            version.to_string()
                        };
                        ui.add(egui::Label::new(egui::RichText::new(&version_cell).weak()))
                            .on_hover_text(version);
                        ui.weak(t.detected_from.as_deref().unwrap_or("手动"));
                        // 路径可选中复制：配步骤引用工具时方便对照
                        ui.add(
                            egui::Label::new(egui::RichText::new(&t.command).monospace())
                                .selectable(true)
                                .wrap(),
                        );
                        ui.end_row();
                    }
                });
            if names.is_empty() {
                ui.weak("（tools.yaml 为空——点下方「⟳ 重新探测系统工具」生成）");
            }
        });

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let probing = main.target_editor.redetect_rx.is_some();
        if ui
            .add_enabled(!probing, egui::Button::new("⟳ 重新探测系统工具"))
            .on_hover_text(
                "后台重新探测 java / maven / gradle / node / git / docker / kubectl / npm / putty\n\
                 （每个版本命令最多 3 秒）。结果合并进 tools.yaml：同名条目更新版本与路径，\n\
                 手动添加的工具与 env 不受影响",
            )
            .clicked()
        {
            let (tx, rx) = std::sync::mpsc::channel();
            main.target_editor.redetect_rx = Some(rx);
            std::thread::spawn(move || {
                let report = crate::env_detect::detect_all();
                let res = crate::config::merge_detection(&report)
                    .map(|n| format!("探测完成：已更新 {n} 个工具 → tools.yaml ✅"))
                    .map_err(|e| format!("写入 tools.yaml 失败: {e}"));
                let _ = tx.send(res);
            });
            main.status_msg = Some("正在重新探测系统工具…".to_string());
        }
        if probing {
            ui.spinner();
            ui.weak(" 探测中（每个工具最多 3 秒）…");
        }
    });
}

fn text_row(ui: &mut egui::Ui, value: &mut String, width: f32) -> bool {
    ui.add(egui::TextEdit::singleline(value).desired_width(width)).changed()
}

fn load_buffers(main: &mut MainState, name: &str) {
    main.target_editor.name_buf = name.to_string();
    // 切换目标：上一次测试提取的指纹属于旧主机，作废防止误回填
    main.target_editor.seen_fp = None;
    main.target_editor.test_result = None;
    let key = cred_key_for(main, name);
    // 克隆目标后在 owned 数据上操作，避免整表借用与 target_editor 写入冲突
    let Some(t) = scope_map_ref(main).and_then(|m| m.get(name)).cloned() else {
        main.target_editor.password_saved = false;
        main.target_editor.transport_was_unset = false;
        main.target_editor.jump_password_saved = false;
        main.target_editor.jump_auth_idx = 1;
        return;
    };
    match &t.target_type {
        TargetType::Ssh { auth, jump, .. } => {
            main.target_editor.kind_idx = 0;
            main.target_editor.auth_idx = auth_index(auth);
            // 跳板认证下拉索引随目标切换（jump 未启用时给密码位，防越界即可）
            main.target_editor.jump_auth_idx =
                jump.as_ref().map(|j| auth_index(&j.auth)).unwrap_or(1);
            main.target_editor.transport_was_unset = t.transport.is_none();
            main.target_editor.transport_idx = match t.transport {
                Some(TransportKind::Russh) => 0,
                Some(TransportKind::Putty) => 1,
                // 旧配置缺省：兼容按 putty，表单提示可切换
                None => 1,
            };
            // 同步修复（putty 被移除的场景）：配置指向 putty（或缺省兼容 putty）
            // 而套件已不在 → 运行必失败。此处把内存副本改成 russh 并标未保存，
            // 配一条明确的状态栏提示——宁可显式提示，也不静默换实现埋排查地雷
            let putty_found = crate::transport::putty::detect_putty_tools().found;
            if !putty_found && t.transport != Some(TransportKind::Russh) {
                if let Some(target) = scope_map_mut(main).and_then(|m| m.get_mut(name)) {
                    target.transport = Some(TransportKind::Russh);
                }
                main.target_editor.transport_idx = 0;
                main.target_editor.transport_was_unset = false;
                main.target_editor.unsaved = true;
                main.status_msg = Some(format!(
                    "⚠ 目标「{name}」此前走 putty 传输，但本机未检测到 PuTTY 套件，\
                     已自动改用 russh（内置）——点「💾 保存」落盘确认"
                ));
            }
        }
        TargetType::Kubernetes { .. } => {
            main.target_editor.kind_idx = 1;
            main.target_editor.transport_was_unset = false;
        }
        TargetType::Local => {
            // local 不在类型下拉里（固定目标），idx 不会被用到；给 0 防越界
            main.target_editor.kind_idx = 0;
            main.target_editor.transport_was_unset = false;
        }
    }
    main.target_editor.password_buf.clear();
    main.target_editor.password_saved =
        crate::secrets::get_password(&key).map(|p| p.is_some()).unwrap_or(false);
    // 跳板机缓冲同步（密码键 = 目标键 + /jump）
    main.target_editor.jump_password_buf.clear();
    main.target_editor.jump_password_saved = crate::secrets::get_password(&format!("{key}/jump"))
        .map(|p| p.is_some())
        .unwrap_or(false);
}

/// 后台线程做 SSH 连接测试 + 服务器体检（按目标传输分发 russh/putty，8 秒超时）；
/// 回填凭据键，保证密码取自本项目的条目。
/// 表单里已输入、尚未点「保存密码」的密码直接参与本次测试（DBeaver 式：
/// 首次配置即可验证连通性，不必先落凭据管理器；临时密码不落任何存储）。
fn start_test(main: &mut MainState) {
    let Some(name) = main.target_editor.selected.clone() else {
        return;
    };
    let Some(mut t) = scope_map_ref(main).and_then(|m| m.get(&name).cloned()) else {
        return;
    };
    if !matches!(t.target_type, TargetType::Ssh { .. }) {
        main.target_editor.test_result =
            Some((false, "只有 SSH 目标支持连接测试".to_string()));
        return;
    }
    if matches!(&t.target_type, TargetType::Ssh { host, .. } if host.trim().is_empty()) {
        main.target_editor.test_result = Some((false, "主机为空，请先填写主机地址".to_string()));
        return;
    }
    // 跳板机前置校验：主机必填、putty 不支持跳板、跳板密码必须已存
    //（表单临时密码仅主目标支持，跳板密码只走凭据管理器）——先报错免白等 8 秒
    if let TargetType::Ssh { jump: Some(j), .. } = &t.target_type {
        if j.host.trim().is_empty() {
            main.target_editor.test_result = Some((
                false,
                "跳板机主机为空，请先在「跳板机」区填写跳板主机地址".to_string(),
            ));
            return;
        }
        if crate::transport::effective_transport(&t) == TransportKind::Putty {
            main.target_editor.test_result = Some((
                false,
                "putty 传输暂不支持跳板：请把该目标的「传输」切换为 russh".to_string(),
            ));
            return;
        }
        if matches!(j.auth, AuthMethod::Password { .. }) {
            let jk = jump_cred_key_for(main, &name);
            let saved = crate::secrets::get_password(&jk)
                .map(|p| p.is_some())
                .unwrap_or(false);
            if !saved {
                main.target_editor.test_result = Some((
                    false,
                    format!(
                    "跳板机密码尚未保存：请在「跳板机」区输入密码并点「保存密码」（凭据键: {jk}）"
                ),
                ));
                return;
            }
        }
    }
    t.cred_key = Some(cred_key_for(main, &name));

    // 已输入未保存的密码：仅本次测试使用
    let typed_password = matches!(
        &t.target_type,
        TargetType::Ssh { auth: AuthMethod::Password { .. }, .. }
    )
    .then(|| main.target_editor.password_buf.clone())
    .filter(|p| !p.is_empty());

    main.target_editor.test_result = None;
    // 旧指纹作废：换目标重测后回填的必须是新错误里的指纹，不能是上一台主机的
    main.target_editor.seen_fp = None;
    let (tx, rx) = std::sync::mpsc::channel();
    main.target_editor.test_rx = Some(rx);
    std::thread::spawn(move || {
        let res = crate::transport::probe_target(&t, typed_password.as_deref())
            .map(|(info, elapsed)| {
                let mut text = info.display(elapsed);
                if typed_password.is_some() {
                    text.push_str(
                        "\n（本次使用表单输入的密码，尚未保存——点「保存密码」写入凭据管理器）",
                    );
                }
                text
            });
        // 载荷带发起目标名：测试在途时切换目标，迟到的结果按名丢弃不渲染
        let _ = tx.send((name, res));
    });
}
