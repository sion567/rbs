//! UI 图标/符号调色板（字形全链核验）。
//!
//! 背景：应用以微软雅黑为主字体（见 app.rs `load_cjk_font`），egui 内置
//! Ubuntu-Light / emoji-icon-font / NotoEmoji 兜底。三个字体都没有的字形
//! 渲染成空白（豆腐块）——已实际踩坑两起：「改名按钮没有名字」（✓）、
//! 「变量表图标不显示」（⛁）。
//!
//! 规则（由下方两个测试强制执行，`cargo test` 时即拦截）：
//! 1. UI 字符串里 >U+2000 的符号只能来自 [`VERIFIED_GLYPHS`]；
//!    汉字 / 全角标点不受限（微软雅黑的职责范围）。
//! 2. 新图标：先在「👁 字形速查」快照（ui_snapshots::emoji_glyph_gallery）
//!    确认真实渲染 → 加入 VERIFIED_GLYPHS → 高频/跨文件复用的提成常量。
//! 3. 一次性符号直接写「字面量」也安全（测试兜底），不必为用而常量化；
//!    常量的价值是语义命名与跨文件复用。
//!
//! 已核验为豆腐的字符（永远别用，历史事故清单）：
//! ⛁ U+26C1　✓ U+2713　✗ U+2717　⌃ U+2303　⌄ U+2304　▴ U+25B4　▾ U+25BE
//! ⎇ U+2387　⏲ U+23F2　⇩ U+21E9　⇮ U+21EE　⧉ U+29C9　🗂 U+1F5C2
//! 🧰 U+1F9F0　🧩 U+1F9E9（后两个仅出现在字形速查测试里）

/// 变量表 / 列表类入口
pub const ICON_VAR_TABLE: char = '📋';
/// 项目分组（归类层节点、移入/移出项目）
pub const ICON_FOLDER: char = '📁';
/// 计时 / 探测等待
pub const ICON_TIMER: char = '⏱';
/// 验证通过 / 满足版本要求
pub const ICON_OK: char = '✔';
/// 验证失败 / 不满足
pub const ICON_FAIL: char = '❌';

/// 全链核验有字形的符号全集（70 个，2026-11-24 用 .NET GlyphTypeface 逐字符
/// 查 msyh.ttc / Ubuntu-Light / emoji-icon-font / NotoEmoji 的 cmap 得出）。
/// [`ui_glyphs_are_covered`] 测试据此扫描全部源码；新增符号时重跑核验再进本表。
///
/// 图标语义对照（新增按钮时按此选，勿另造同义图标）：
/// - 保存 / 落盘 / 导出 = 💾　复制 = 📋　删除 = 🗑　预览 = 👁　运行 = ▶
/// - 设置 = ⚙　工具 = 🔧　目标 = 🎯　分组/归类 = 📁　变量表/列表 = 📋
/// - 计时 / 探测 = ⏱　定时 = ⏰　网络 = 🌐　终端 = 🖥　锁 = 🔒
/// - 通过 = ✔　失败 = ❌　警告 = ⚠　成功 = ✅　提示 = ℹ　疑问 = ❓
///
/// 唯一消费方是下方 cfg(test) 的测试（运行时读源码比对），非测试编译期
/// 确实无引用——豁免 dead_code 是刻意的，不是漏用。
#[cfg_attr(not(test), allow(dead_code))]
pub const VERIFIED_GLYPHS: &str =
    "—•…‹›ℹ←↑→↓↪≈⏭⏰⏱⏳⏵⏷⏹①②③④⑤⑥⑦─▲▶▼●⚒⚖⚙⚠⛔✅✉✏✔❌❓❔⟳⬇🌐🎯👀👁💻💾📁📂📄📋📌📦📨🔌🔍🔒🔔🔧🔴🕘🖥🗑🙈🚫🛠";

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// 源码里只能出现 VERIFIED_GLYPHS 内的符号（+ 汉字/全角标点）。
    /// 防再次混入整条字体链都没有字形的字符——⛁/✓/🗂 三连坑的根治：
    /// 此后写错字符在 `cargo test` 阶段就会失败，而不是上线后用户看到空白按钮。
    #[test]
    fn ui_strings_only_use_verified_glyphs() {
        fn is_cjk(cp: u32) -> bool {
            // 与 build.rs collect_ui_chars 的 CJK 判定一致；全角区一并放行
            (0x2E80..=0x9FFF).contains(&cp) || (0xFF00..=0xFFEF).contains(&cp)
        }
        let mut offenders: Vec<String> = Vec::new();
        let mut visit = |dir: &Path| {
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                let Ok(rd) = std::fs::read_dir(&d) else {
                    continue;
                };
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                        continue;
                    }
                    if p.extension().map(|x| x == "rs") != Some(true) {
                        continue;
                    }
                    // 字形速查快照刻意收录豆腐字符做诊断，不在拦截范围
                    if p.file_name().map(|n| n == "ui_snapshots.rs") == Some(true) {
                        continue;
                    }
                    let Ok(text) = std::fs::read_to_string(&p) else {
                        continue;
                    };
                    let rel = p.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap_or(&p);
                    for line in text.lines() {
                        let mut s = line.trim();
                        if s.starts_with("//") {
                            continue;
                        }
                        // 行内尾注释裁掉（避免注释里的反面教材被误报）。
                        // 按 // 前引号数的奇偶判断是否在字符串字面量内——
                        // "https://…" 这类 URL 里的 // 若被当注释截断，
                        // 该行 URL 之后的真实 UI 字符就不会被扫描（漏报）
                        if let Some(pos) = s.find("//") {
                            if s[..pos].matches('"').count() % 2 == 0 {
                                s = &s[..pos];
                            }
                        }
                        for c in s.chars() {
                            let cp = c as u32;
                            if cp > 0x2000 && !is_cjk(cp) && !VERIFIED_GLYPHS.contains(c) {
                                offenders.push(format!(
                                    "{}: U+{cp:04X} {c:?}",
                                    rel.display()
                                ));
                            }
                        }
                    }
                }
            }
        };
        visit(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
        assert!(
            offenders.is_empty(),
            "以下字符在字体链（微软雅黑 + egui 内置）中无字形，渲染成空白：\n{}\n\
             请换成 VERIFIED_GLYPHS 内的等价符号（见 src/ui/icons.rs）；\
             确需新符号：先在「👁 字形速查」确认渲染，再核验后加入该表",
            offenders.join("\n")
        );
    }

    /// 图标常量必须 ⊆ VERIFIED_GLYPHS。常量当前用字面量字符书写（扫描测试
    /// 同样覆盖）；若有人改用 \u{...} 转义写法绕过扫描，本测试仍然兜住。
    #[test]
    fn icon_constants_are_verified() {
        for c in [
            ICON_VAR_TABLE,
            ICON_FOLDER,
            ICON_TIMER,
            ICON_OK,
            ICON_FAIL,
        ] {
            assert!(
                VERIFIED_GLYPHS.contains(c),
                "图标常量 {c:?} 不在 VERIFIED_GLYPHS 核验表内"
            );
        }
    }
}
