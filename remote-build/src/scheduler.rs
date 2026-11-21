//! 定时触发（GUI 内嵌调度器，设计文档 v0.5 实施补充「定时触发」）。
//!
//! 职责边界：本模块只做**纯调度逻辑**——cron 表达式解析 / 下次触发时刻 /
//! 人话描述 / 宽限判定；到点后的实际启动（置选中 → launch_run）在 app.rs，
//! 通知 / 历史 / 日志复用普通运行的 JobEnd 链路（trigger = "schedule"）。
//!
//! 语义约定：
//! - app 需保持运行（可最小化，`logic()` 的 2s 心跳保证后台仍走帧）；错过
//!   超过 [`MISSED_GRACE_SECS`] 的触发**不补跑**（机器休眠 / 未开机的凌晨场景
//!   宁可跳过也不该上班后突然补一发），只重算下次时刻；
//! - 到点时若有流程在跑（GUI 单运行槽）→ 本次跳过，不排队不叠加；
//! - schedule 与 confirm 互斥：带确认门的流程禁止定时（调用方兜底校验）。
//!
//! cron 语义（`cron` crate）：5 段「分 时 日 月 周」或 6 段（带秒）；此处统一
//! 把 5 段补秒位 "0" 归一。注意 crate 的星期字段是 **1=周日 … 7=周六**（chrono
//! 的 num_days_from_sunday 口径），与 vixie cron 的 0=周日 不同——@weekly 别名
//! 与 [`humanize`] 都按此口径，见 tests。

use chrono::{DateTime, Local};
use std::str::FromStr;

/// 错过触发的不补跑宽限窗：now - 计划时刻 超过它 → 视为陈旧（休眠/关机期间），跳过
pub const MISSED_GRACE_SECS: i64 = 300;

/// @别名 → 标准 5 段表达式（vixie cron 同义；@weekly = 周日 00:00，见模块注释星期口径）
const ALIASES: &[(&str, &str)] = &[
    ("@hourly", "0 * * * *"),
    ("@daily", "0 0 * * *"),
    ("@midnight", "0 0 * * *"),
    ("@weekly", "0 0 * * 1"),
    ("@monthly", "0 0 1 * *"),
    ("@yearly", "0 0 1 1 *"),
    ("@annually", "0 0 1 1 *"),
];

/// 已解析的定时规格：cron 负责计算下次触发
#[derive(Debug, Clone)]
pub struct ScheduleSpec {
    cron: cron::Schedule,
}

impl ScheduleSpec {
    /// 严格晚于 from 的下一次触发时刻（Local 时区；None = 该表达式未来不再触发）
    pub fn next_after(&self, from: DateTime<Local>) -> Option<DateTime<Local>> {
        self.cron.after(&from).next()
    }
}

/// 解析 cron 表达式：支持 @别名、5 段（自动补秒位）、6 段（带秒）
pub fn parse_schedule(cron: &str) -> Result<ScheduleSpec, String> {
    let trimmed = cron.trim();
    if trimmed.is_empty() {
        return Err("cron 表达式为空".to_string());
    }
    let normalized = normalize(trimmed);
    cron::Schedule::from_str(&normalized)
        .map(|cron| ScheduleSpec { cron })
        .map_err(|e| format!("cron 表达式无效「{trimmed}」: {e}"))
}

/// 别名展开 + 5 段补秒位（cron crate 要求 6 段起；别名表也存 5 段，展开后统一补）
fn normalize(spec: &str) -> String {
    let lower = spec.trim().to_ascii_lowercase();
    let expanded = match ALIASES.iter().find(|(a, _)| *a == lower) {
        Some((_, e)) => (*e).to_string(),
        None => lower,
    };
    // 5 段 → "0 " 前缀补秒位；6/7 段原样交给 crate
    let fields = expanded.split_whitespace().count();
    if fields == 5 {
        format!("0 {expanded}")
    } else {
        expanded
    }
}

const WEEKDAYS: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];

/// cron 表达式的人话描述（识别不了的回退原文）。
/// 只覆盖常见形态：每 N 分钟 / 每小时第 M 分 / 每天 / 每周X / 每月 D 日的定点时刻。
pub fn humanize(cron: &str) -> String {
    let normalized = normalize(cron);
    let f: Vec<&str> = normalized.split_whitespace().collect();
    // 归一后固定 6 段（秒 分 时 日 月 周）；解析失败的直接回退原文
    if f.len() != 6 || f[0] != "0" {
        return cron.trim().to_string();
    }
    let (min, hour, dom, mon, dow) = (f[1], f[2], f[3], f[4], f[5]);
    let time = |h: &str, m: &str| match (h.parse::<u32>(), m.parse::<u32>()) {
        (Ok(h), Ok(m)) => format!(" {h:02}:{m:02}"),
        _ => String::new(),
    };

    // 分钟步进：*/N * * * *（其余字段必须全是 *）
    if let Some(step) = min.strip_prefix("*/") {
        if hour == "*" && dom == "*" && mon == "*" && dow == "*" {
            return format!("每 {step} 分钟");
        }
    }
    if min == "*" {
        return cron.trim().to_string();
    }
    // 每小时第 M 分
    if hour == "*" && dom == "*" && mon == "*" && dow == "*" {
        return format!("每小时第 {min} 分");
    }
    let at = time(hour, min);
    // 每天 / 每周X / 每月 D 日（星期与日都限定时不做人话合成，回退原文）
    if dom == "*" && mon == "*" && dow == "*" {
        return format!("每天{at}");
    }
    if dom == "*" && mon == "*" && dow != "*" {
        if let Some(d) = dow.parse::<usize>().ok().filter(|d| (1..=7).contains(d)) {
            return format!("每{}{at}", WEEKDAYS[d - 1]);
        }
    }
    if dom != "*" && mon == "*" && dow == "*" {
        if let Ok(d) = dom.parse::<u32>() {
            return format!("每月 {d} 日{at}");
        }
    }
    cron.trim().to_string()
}

/// 调度缓存条目：app.rs 每帧 tick 消费，设置页「⏰ 定时」直接展示
#[derive(Debug, Clone)]
pub struct ScheduleEntry {
    pub project: String,
    pub job: String,
    /// 用户原文（UI 显示 + enabled 切换时写回）
    pub cron: String,
    pub enabled: bool,
    /// 与 confirm 互斥冲突（手改 YAML 绕过编辑器时）：调度跳过，UI 显 ⚠
    pub confirm_conflict: bool,
    /// 解析结果；None = cron 无效（UI 显 ⚠，调度跳过）
    pub spec: Option<ScheduleSpec>,
    /// 下次触发时刻（enabled 且解析成功时才有）
    pub next: Option<DateTime<Local>>,
}

impl ScheduleEntry {
    /// 到期判定：计划时刻已到、且仍在宽限窗内（陈旧的交给重算）
    pub fn is_due(&self, now: DateTime<Local>) -> bool {
        match self.next {
            Some(t) if now >= t => now.timestamp() - t.timestamp() <= MISSED_GRACE_SECS,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// 固定参考时刻：2026-11-21（周六）14:30 本地时间
    fn sat() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 21, 14, 30, 0).single().unwrap()
    }

    #[test]
    fn aliases_expand_to_same_fire_times() {
        let from = sat();
        for (alias, expanded) in [("@daily", "0 0 * * *"), ("@weekly", "0 0 * * 1")] {
            let a = parse_schedule(alias).unwrap();
            let e = parse_schedule(expanded).unwrap();
            assert_eq!(a.next_after(from), e.next_after(from), "{alias} vs {expanded}");
        }
    }

    #[test]
    fn five_fields_normalized_with_seconds() {
        // 5 段补秒位后与手写 6 段等价
        let from = sat();
        let five = parse_schedule("0 3 * * *").unwrap();
        let six = parse_schedule("0 0 3 * * *").unwrap();
        assert_eq!(five.next_after(from), six.next_after(from));
    }

    #[test]
    fn next_fire_daily_three_am() {
        let next = parse_schedule("0 3 * * *").unwrap().next_after(sat()).unwrap();
        assert_eq!(next.format("%Y-%m-%d %H:%M").to_string(), "2026-11-22 03:00");
    }

    #[test]
    fn day_of_week_one_is_sunday() {
        // cron crate 星期口径：1 = 周日。周六 14:30 出发 → 下个「1」是 11-22（周日）
        let next = parse_schedule("0 0 * * 1").unwrap().next_after(sat()).unwrap();
        assert_eq!(next.format("%Y-%m-%d").to_string(), "2026-11-22");
        assert_eq!(next.format("%a").to_string().to_lowercase(), "sun");
    }

    #[test]
    fn humanize_common_patterns() {
        assert_eq!(humanize("0 3 * * *"), "每天 03:00");
        assert_eq!(humanize("@daily"), "每天 00:00");
        assert_eq!(humanize("*/15 * * * *"), "每 15 分钟");
        assert_eq!(humanize("30 * * * *"), "每小时第 30 分");
        assert_eq!(humanize("@weekly"), "每周日 00:00");
        assert_eq!(humanize("0 9 * * 2"), "每周一 09:00");
        assert_eq!(humanize("0 3 1 * *"), "每月 1 日 03:00");
        // 复杂形态回退原文
        assert_eq!(humanize("0 3 * * 1-5"), "0 3 * * 1-5");
        assert_eq!(humanize("不是cron"), "不是cron");
    }

    #[test]
    fn invalid_expressions_rejected() {
        assert!(parse_schedule("").is_err());
        assert!(parse_schedule("   ").is_err());
        assert!(parse_schedule("abc").is_err());
        assert!(parse_schedule("99 99 * * *").is_err());
    }

    #[test]
    fn due_respects_grace_window() {
        let entry = ScheduleEntry {
            project: "p".into(),
            job: "j".into(),
            cron: "0 3 * * *".into(),
            enabled: true,
            confirm_conflict: false,
            spec: None,
            next: Some(sat()),
        };
        // 到点 1 分钟内 = 到期；超宽限窗 = 陈旧不触发
        assert!(entry.is_due(sat() + chrono::Duration::seconds(60)));
        assert!(!entry.is_due(sat() + chrono::Duration::seconds(MISSED_GRACE_SECS + 1)));
        assert!(!entry.is_due(sat() - chrono::Duration::seconds(1)));
    }
}
