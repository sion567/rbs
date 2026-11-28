//! 首次启动引导页（设计文档 §7.1 探测结果页 / §9.3）。

use crate::env_detect::{self, DetectionReport};
use eframe::egui;
use egui::Color32;

pub struct FirstRunPage {
    report_rx: Option<std::sync::mpsc::Receiver<DetectionReport>>,
    pub report: Option<DetectionReport>,
    pub error: Option<String>,
    confirmed: bool,
}

impl FirstRunPage {
    pub fn new() -> Self {
        Self {
            report_rx: Some(env_detect::detect_async()),
            report: None,
            error: None,
            confirmed: false,
        }
    }

    /// 测试专用：不起后台探测线程（report_rx = None → 恒走「探测中」分支），
    /// 快照基线不受探测线程完成时序影响
    #[cfg(test)]
    pub fn new_without_detection() -> Self {
        Self {
            report_rx: None,
            report: None,
            error: None,
            confirmed: false,
        }
    }

    pub fn confirmed(&self) -> bool {
        self.confirmed
    }

    /// 初始化失败后复位（app 层调用）：下次点按钮才重试，不再每帧自动重跑
    pub fn clear_confirmed(&mut self) {
        self.confirmed = false;
    }

    /// 渲染引导页；用户点击「初始化并进入」后 confirmed() 变为 true
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // 接收后台探测结果
        if let Some(rx) = &self.report_rx {
            match rx.try_recv() {
                Ok(report) => {
                    self.report = Some(report);
                    self.report_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // 探测线程 panic / 异常退出：不清 report_rx 会永远转圈。
                    // 落错误文案兜底（探测可重启应用重试）
                    self.report_rx = None;
                    if self.report.is_none() {
                        self.error = Some("环境探测线程异常终止——请重启应用重试".to_string());
                    }
                }
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.heading("Remote Build System — 首次启动");
                // 显示解析后的实际目录：REMOTE_BUILD_HOME 重定向时避免误导（如测试时指向 temp）
                ui.label(format!(
                    "已扫描系统环境变量与 PATH，确认后生成配置文件到 {}",
                    crate::config::app_root().display()
                ));
                if std::env::var_os("REMOTE_BUILD_HOME").is_some() {
                    ui.weak("（检测到 REMOTE_BUILD_HOME，数据目录已被重定向到上面路径）");
                }
            });
            ui.add_space(16.0);

            match &self.report {
                None => {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Spinner::new().size(32.0));
                        ui.label("正在探测开发环境（java / mvn / gradle / node / git / docker / kubectl / mysql / pgsql / 7z / PuTTY）…");
                    });
                    ctx.request_repaint_after(std::time::Duration::from_millis(120));
                    return;
                }
                Some(report) => {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        egui::Grid::new("detected_tools")
                            .num_columns(4)
                            .spacing([12.0, 6.0])
                            .show(ui, |ui| {
                                ui.strong("状态");
                                ui.strong("工具");
                                ui.strong("版本");
                                ui.strong("来源");
                                ui.end_row();

                                for t in &report.tools {
                                    let (icon, color) = if t.ok {
                                        ("✅", Color32::from_rgb(120, 200, 120))
                                    } else {
                                        ("❌", Color32::from_rgb(200, 120, 120))
                                    };
                                    ui.colored_label(color, icon);
                                    ui.label(&t.name);
                                    ui.label(t.version.as_deref().unwrap_or("-"));
                                    ui.label(if t.ok { &t.source } else { "未找到" });
                                    ui.end_row();
                                }

                                let (icon, color, ver, src) = if report.putty.found {
                                    (
                                        "✅",
                                        Color32::from_rgb(120, 200, 120),
                                        report.putty.version.as_deref().unwrap_or("-"),
                                        report.putty.source.as_str(),
                                    )
                                } else {
                                    ("❌", Color32::from_rgb(200, 120, 120), "-", "未找到")
                                };
                                ui.colored_label(color, icon);
                                ui.label("putty");
                                ui.label(ver);
                                ui.label(src);
                                ui.end_row();
                            });

                        if !report.putty.found {
                            ui.add_space(8.0);
                            ui.colored_label(
                                Color32::from_rgb(230, 180, 80),
                                "⚠ 未找到 PuTTY：transport: putty 的目标不可用（russh 默认传输不受影响）。\
                                 可安装 PuTTY，或在 ⚙ 设置 → 🔧 工具管理 → putty 指定套件目录。",
                            );
                        }

                        ui.add_space(20.0);
                        ui.vertical_centered(|ui| {
                            if ui
                                .add(egui::Button::new("初始化并进入").min_size(egui::vec2(160.0, 32.0)))
                                .clicked()
                            {
                                self.confirmed = true;
                            }
                        });
                    });
                }
            }

            if let Some(err) = &self.error {
                ui.add_space(8.0);
                ui.colored_label(Color32::from_rgb(220, 90, 90), format!("初始化失败: {err}"));
            }
        });
    }
}
