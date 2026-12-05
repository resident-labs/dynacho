use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::manifest::{PIN_PREFIX, USAGE_PREFIX};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SandboxTier {
    Isolate,
    #[default]
    Vm,
}

const DEFAULT_VM_TOOLS: [&str; 4] = ["run_command", "shell", "bash", "exec_command"];

fn default_true() -> bool {
    true
}

fn default_memory_gib() -> u32 {
    1
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum MonthlyBudget {
    #[default]
    Unlimited,
    GibHours {
        limit_gib_hours: u64,
        #[serde(default = "default_memory_gib")]
        memory_gib: u32,
        #[serde(default = "default_true")]
        hard_cap: bool,
    },
    UsdCents {
        limit_cents: u64,
        rate_cents_per_hour: u64,
        #[serde(default = "default_true")]
        hard_cap: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TierConfig {
    pub runtime_id: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub tier: SandboxTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    #[serde(default)]
    pub monthly_budget: MonthlyBudget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RouterPolicy {
    #[serde(default)]
    pub tiers: Vec<TierConfig>,
    #[serde(default = "default_true")]
    pub isolate_first: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolate_runtime_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_tools: Option<Vec<String>>,
}

impl Default for RouterPolicy {
    fn default() -> Self {
        Self {
            tiers: Vec::new(),
            isolate_first: true,
            isolate_runtime_id: None,
            vm_tools: None,
        }
    }
}

pub(crate) fn is_disallowed_sandbox_runtime(runtime_id: &str) -> bool {
    matches!(
        runtime_id.trim().to_ascii_lowercase().as_str(),
        "local" | "host"
    )
}

pub(crate) fn tool_requires_vm(policy: &RouterPolicy, tool_name: &str, arguments: &Value) -> bool {
    if let Some(backend) = arguments.get("backend").and_then(Value::as_str)
        && matches!(
            backend.trim().to_ascii_lowercase().as_str(),
            "container" | "vm"
        )
    {
        return true;
    }
    let name = tool_name.trim();
    if let Some(custom) = &policy.vm_tools {
        return custom.iter().any(|entry| entry.eq_ignore_ascii_case(name));
    }
    if DEFAULT_VM_TOOLS
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if name.eq_ignore_ascii_case("code_exec") {
        let lang = arguments
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        return !matches!(
            lang.as_str(),
            "" | "js" | "javascript" | "ts" | "typescript" | "nacho-script"
        );
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PinRecord {
    pub session_id: String,
    pub runtime_id: String,
    pub service: String,
    #[serde(default, skip_serializing)]
    pub host_fallback: bool,
    #[serde(default)]
    pub pinned_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_since_ms: Option<u64>,
}

impl PinRecord {
    pub(crate) fn is_legacy_host_pin(&self) -> bool {
        self.host_fallback
            || self.service.trim().is_empty()
            || is_disallowed_sandbox_runtime(&self.runtime_id)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MonthlyUsage {
    #[serde(default)]
    pub active_secs: u64,
    #[serde(default)]
    pub gib_secs: u64,
    #[serde(default)]
    pub estimated_usd_cents: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

pub(crate) fn pin_key(session_id: &str) -> String {
    format!("{PIN_PREFIX}{session_id}")
}

pub(crate) fn usage_key(now_ms: u64, runtime_id: &str) -> String {
    format!("{USAGE_PREFIX}{}:{runtime_id}", year_month_utc(now_ms))
}

pub(crate) fn is_over_budget(tier: &TierConfig, usage: &MonthlyUsage) -> bool {
    match tier.monthly_budget {
        MonthlyBudget::Unlimited => false,
        MonthlyBudget::GibHours {
            limit_gib_hours,
            hard_cap,
            ..
        } => hard_cap && usage.gib_secs >= limit_gib_hours.saturating_mul(3600),
        MonthlyBudget::UsdCents {
            limit_cents,
            hard_cap,
            ..
        } => hard_cap && usage.estimated_usd_cents >= limit_cents,
    }
}

pub(crate) fn accrue_usage(
    usage: &mut MonthlyUsage,
    tier: Option<&TierConfig>,
    elapsed_secs: u64,
    now_ms: u64,
) {
    if elapsed_secs == 0 {
        return;
    }
    usage.active_secs = usage.active_secs.saturating_add(elapsed_secs);
    usage.updated_at_ms = now_ms;
    let Some(tier) = tier else {
        return;
    };
    match tier.monthly_budget {
        MonthlyBudget::Unlimited => {}
        MonthlyBudget::GibHours { memory_gib, .. } => {
            let delta = elapsed_secs.saturating_mul(u64::from(memory_gib.max(1)));
            usage.gib_secs = usage.gib_secs.saturating_add(delta);
        }
        MonthlyBudget::UsdCents {
            rate_cents_per_hour,
            ..
        } => {
            let total_cents = usage
                .active_secs
                .saturating_mul(rate_cents_per_hour)
                .div_ceil(3600);
            usage.estimated_usd_cents = total_cents;
        }
    }
}

pub(crate) fn elapsed_billable_secs(since_ms: u64, now_ms: u64) -> u64 {
    if now_ms <= since_ms {
        return 0;
    }
    now_ms.saturating_sub(since_ms).div_ceil(1000)
}

pub(crate) fn year_month_utc(now_ms: u64) -> String {
    let days = i64::try_from(now_ms / 86_400_000).unwrap_or(0);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}")
}
