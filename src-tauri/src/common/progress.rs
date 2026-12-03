//! 加载进度格式化（规格：两位小数、非有限值/未知、避免提前 100%）。
//!
//! - 未知（None / NaN / Infinity）→ 「等待上报」
//! - 未就绪时上限 99.99%，就绪后才允许 100.00%（防止 99.999 舍入提前宣告完成）
//! - 统一两位小数：37.456% → "37.46"，8% → "8.00"

/// 是否可显示为 100.00
pub fn fmt_pct(v: Option<f64>, ready: bool) -> String {
    match v {
        None => "等待上报".to_string(),
        Some(x) if !x.is_finite() => "等待上报".to_string(),
        Some(x) => {
            let mut p = x.clamp(0.0, 100.0);
            // 两位小数舍入也不允许提前出现 100.00
            if !ready && p > 99.99 {
                p = 99.99;
            }
            format!("{p:.2}")
        }
    }
}

/// 进度条数值：非有限/未知返回 None（前端 `el-progress` 用 0 但文字显示等待上报）
pub fn pct_value(v: Option<f64>, ready: bool) -> Option<f64> {
    let x = v.filter(|x| x.is_finite())?.clamp(0.0, 100.0);
    Some(if !ready && x > 99.99 { 99.99 } else { x })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_decimals() {
        assert_eq!(fmt_pct(Some(37.456), false), "37.46");
        assert_eq!(fmt_pct(Some(8.0), false), "8.00");
        assert_eq!(fmt_pct(Some(0.0), false), "0.00");
        assert_eq!(fmt_pct(Some(99.994), false), "99.99");
    }

    #[test]
    fn unknown_values() {
        assert_eq!(fmt_pct(None, false), "等待上报");
        assert_eq!(fmt_pct(Some(f64::NAN), false), "等待上报");
        assert_eq!(fmt_pct(Some(f64::INFINITY), false), "等待上报");
        assert_eq!(pct_value(None, true), None);
        assert_eq!(pct_value(Some(f64::NAN), true), None);
    }

    #[test]
    fn no_early_completion() {
        assert_eq!(fmt_pct(Some(100.0), false), "99.99");
        assert_eq!(fmt_pct(Some(100.0), true), "100.00");
        assert_eq!(fmt_pct(Some(99.999), false), "99.99");
    }

    #[test]
    fn clamped() {
        assert_eq!(fmt_pct(Some(-5.0), false), "0.00");
        assert_eq!(fmt_pct(Some(1000.0), true), "100.00");
    }
}
