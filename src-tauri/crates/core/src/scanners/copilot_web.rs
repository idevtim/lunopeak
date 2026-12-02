//! GitHub Copilot's monthly AI-credit allowance, from
//! `gh api /copilot_internal/user` (`quota_snapshots.premium_interactions`).
//! It goes through the user's own `gh` login, as the PR views do: LunoPeak
//! never reads or stores a GitHub token. No `gh`, or not signed in, means no
//! row. Undocumented endpoint, so every field is optional.

use crate::models::{ProviderUsage, UsageWindow};
use crate::process_ext::NoWindow;
use serde::Deserialize;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a fetch is reused. Copilot's credits move per request, but the
/// card and the tray both poll, and each fetch spawns `gh`.
const TTL: Duration = Duration::from_secs(2 * 60);

static CACHE: Mutex<Option<(Instant, Option<ProviderUsage>)>> = Mutex::new(None);

#[derive(Deserialize, Default)]
struct User {
    copilot_plan: Option<String>,
    quota_reset_date_utc: Option<String>,
    quota_reset_date: Option<String>,
    #[serde(default)]
    quota_snapshots: Snapshots,
}

#[derive(Deserialize, Default)]
struct Snapshots {
    premium_interactions: Option<Quota>,
}

#[derive(Deserialize, Default)]
struct Quota {
    entitlement: Option<f64>,
    quota_remaining: Option<f64>,
    remaining: Option<f64>,
    percent_remaining: Option<f64>,
    #[serde(default)]
    unlimited: bool,
}

/// The Copilot row, from cache unless `force` or stale.
pub fn usage(force: bool) -> Option<ProviderUsage> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, cached)) = cache.as_ref() {
        if !force && at.elapsed() < TTL {
            return cached.clone();
        }
    }
    let fresh = fetch().and_then(|raw| parse(&raw));
    *cache = Some((Instant::now(), fresh.clone()));
    fresh
}

fn fetch() -> Option<String> {
    let out = Command::new("gh")
        .no_window()
        .args(["api", "/copilot_internal/user"])
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Copilot's plans by monthly credit allowance (base + flex), which says more
/// than the API's `copilot_plan` ("individual").
fn plan_name(entitlement: f64, fallback: Option<String>) -> Option<String> {
    match entitlement.round() as i64 {
        1_500 => Some("Pro".into()),
        7_000 => Some("Pro+".into()),
        20_000 => Some("Max".into()),
        _ => fallback,
    }
}

pub fn parse(raw: &str) -> Option<ProviderUsage> {
    let user: User = serde_json::from_str(raw).ok()?;
    let q = user.quota_snapshots.premium_interactions?;
    let entitlement = q.entitlement.unwrap_or(0.0);
    let remaining = q.quota_remaining.or(q.remaining).unwrap_or(entitlement);
    let used = (entitlement - remaining).max(0.0);
    let used_percent = match q.percent_remaining {
        Some(left) => Some((100.0 - left).clamp(0.0, 100.0)),
        None if entitlement > 0.0 => Some((used / entitlement * 100.0).clamp(0.0, 100.0)),
        None => None,
    };
    let resets_at = user
        .quota_reset_date_utc
        .as_deref()
        .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
        .map(|d| d.timestamp())
        .or_else(|| {
            let day = chrono::NaiveDate::parse_from_str(user.quota_reset_date.as_deref()?, "%Y-%m-%d").ok()?;
            Some(day.and_hms_opt(0, 0, 0)?.and_utc().timestamp())
        });
    let month = UsageWindow {
        used_percent: (!q.unlimited).then_some(used_percent).flatten(),
        tokens: 0,
        // AI credits are $0.01 each.
        cost_usd: used * 0.01,
        message_count: 0,
        resets_at,
        window_seconds: 30 * 24 * 60 * 60,
        unlimited: q.unlimited,
        label: Some("This month".into()),
    };
    // Copilot has one allowance; the second slot stays empty, as Cursor's does.
    let empty = UsageWindow {
        used_percent: None,
        tokens: 0,
        cost_usd: 0.0,
        message_count: 0,
        resets_at: None,
        window_seconds: 7 * 24 * 60 * 60,
        unlimited: false,
        label: None,
    };
    Some(ProviderUsage {
        provider: crate::agents::Agent::Copilot.id().into(),
        plan: plan_name(entitlement, user.copilot_plan),
        five_hour: month,
        weekly: empty,
        notice: None,
        model_limits: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from a real response, 2026-12-01.
    const RAW: &str = r#"{"copilot_plan":"individual","quota_reset_date":"2027-01-01",
      "quota_reset_date_utc":"2027-01-01T00:00:00.000Z","token_based_billing":true,
      "quota_snapshots":{
        "chat":{"unlimited":true,"percent_remaining":100.0,"entitlement":0},
        "premium_interactions":{"overage_permitted":false,"percent_remaining":97.6,"quota_remaining":1465.3,
          "unlimited":false,"credits_used":34,"remaining":1465,"entitlement":1500}}}"#;

    #[test]
    fn reads_the_monthly_credit_allowance() {
        let p = parse(RAW).unwrap();
        assert_eq!(p.provider, "copilot");
        assert_eq!(p.plan.as_deref(), Some("Pro"));
        let m = &p.five_hour;
        assert!((m.used_percent.unwrap() - 2.4).abs() < 1e-9);
        assert!((m.cost_usd - 0.347).abs() < 1e-9);
        assert_eq!(m.resets_at, Some(1_798_761_600));
        assert_eq!(m.label.as_deref(), Some("This month"));
        assert_eq!(p.weekly.used_percent, None);
    }

    #[test]
    fn no_allowance_no_row() {
        assert!(parse(r#"{"quota_snapshots":{}}"#).is_none());
        assert!(parse("not json").is_none());
    }
}
