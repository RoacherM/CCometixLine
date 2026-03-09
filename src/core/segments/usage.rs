use super::{Segment, SegmentData};
use crate::config::{InputData, SegmentId};
use crate::utils::credentials;
use chrono::{DateTime, Duration, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Deserialize)]
struct ApiUsageResponse {
    five_hour: Option<UsagePeriod>,
    seven_day: Option<UsagePeriod>,
}

#[derive(Debug, Deserialize)]
struct UsagePeriod {
    utilization: f64,
    resets_at: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ApiUsageCache {
    five_hour_utilization: Option<f64>,
    seven_day_utilization: Option<f64>,
    five_hour_resets_at: Option<String>,
    seven_day_resets_at: Option<String>,
    cached_at: String,
}

#[derive(Default)]
pub struct UsageSegment;

impl UsageSegment {
    pub fn new() -> Self {
        Self
    }

    fn get_circle_icon(utilization_pct: f64) -> String {
        match utilization_pct as u8 {
            0..=12 => "\u{f0a9e}".to_string(),  // circle_slice_1
            13..=25 => "\u{f0a9f}".to_string(), // circle_slice_2
            26..=37 => "\u{f0aa0}".to_string(), // circle_slice_3
            38..=50 => "\u{f0aa1}".to_string(), // circle_slice_4
            51..=62 => "\u{f0aa2}".to_string(), // circle_slice_5
            63..=75 => "\u{f0aa3}".to_string(), // circle_slice_6
            76..=87 => "\u{f0aa4}".to_string(), // circle_slice_7
            _ => "\u{f0aa5}".to_string(),        // circle_slice_8
        }
    }

    /// Format reset time as a short, human-friendly label.
    /// For 5-hour windows: "→4am", "→11pm"
    /// For 7-day windows: "→thu,2pm"
    fn format_5h_reset(reset_time_str: &str) -> Option<String> {
        let dt = DateTime::parse_from_rfc3339(reset_time_str).ok()?;
        let mut local_dt = dt.with_timezone(&Local);
        // Round to nearest hour
        if local_dt.minute() > 30 {
            local_dt += Duration::hours(1);
        }
        let hour = local_dt.hour();
        let (h12, ampm) = if hour == 0 {
            (12, "am")
        } else if hour < 12 {
            (hour, "am")
        } else if hour == 12 {
            (12, "pm")
        } else {
            (hour - 12, "pm")
        };
        Some(format!("→{}{}", h12, ampm))
    }

    fn format_7d_reset(reset_time_str: &str) -> Option<String> {
        let dt = DateTime::parse_from_rfc3339(reset_time_str).ok()?;
        let mut local_dt = dt.with_timezone(&Local);
        if local_dt.minute() > 30 {
            local_dt += Duration::hours(1);
        }
        let weekday = local_dt.format("%a").to_string().to_lowercase();
        let hour = local_dt.hour();
        let (h12, ampm) = if hour == 0 {
            (12, "am")
        } else if hour < 12 {
            (hour, "am")
        } else if hour == 12 {
            (12, "pm")
        } else {
            (hour - 12, "pm")
        };
        Some(format!("→{},{}{}", weekday, h12, ampm))
    }

    /// Check if a reset time is still in the future (window is active).
    fn is_window_active(reset_time_str: &str) -> bool {
        if let Ok(dt) = DateTime::parse_from_rfc3339(reset_time_str) {
            dt > Utc::now()
        } else {
            false
        }
    }

    fn get_cache_path() -> Option<std::path::PathBuf> {
        let home = dirs::home_dir()?;
        Some(
            home.join(".claude")
                .join("ccline")
                .join(".api_usage_cache.json"),
        )
    }

    fn load_cache(&self) -> Option<ApiUsageCache> {
        let cache_path = Self::get_cache_path()?;
        if !cache_path.exists() {
            return None;
        }
        let content = std::fs::read_to_string(&cache_path).ok()?;
        serde_json::from_str(&content).ok()
    }

    fn save_cache(&self, cache: &ApiUsageCache) {
        if let Some(cache_path) = Self::get_cache_path() {
            if let Some(parent) = cache_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(cache) {
                let _ = std::fs::write(&cache_path, json);
            }
        }
    }

    fn delete_cache(&self) {
        if let Some(cache_path) = Self::get_cache_path() {
            let _ = std::fs::remove_file(&cache_path);
        }
    }

    fn is_cache_valid(&self, cache: &ApiUsageCache, cache_duration: u64) -> bool {
        if let Ok(cached_at) = DateTime::parse_from_rfc3339(&cache.cached_at) {
            let now = Utc::now();
            let elapsed = now.signed_duration_since(cached_at.with_timezone(&Utc));
            elapsed.num_seconds() < cache_duration as i64
        } else {
            false
        }
    }

    fn get_claude_code_version() -> String {
        use std::process::Command;

        let output = Command::new("npm")
            .args(["view", "@anthropic-ai/claude-code", "version"])
            .output();

        match output {
            Ok(output) if output.status.success() => {
                let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !version.is_empty() {
                    return format!("claude-code/{}", version);
                }
            }
            _ => {}
        }

        "claude-code".to_string()
    }

    fn get_proxy_from_settings() -> Option<String> {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .ok()?;
        let settings_path = format!("{}/.claude/settings.json", home);

        let content = std::fs::read_to_string(&settings_path).ok()?;
        let settings: serde_json::Value = serde_json::from_str(&content).ok()?;

        settings
            .get("env")?
            .get("HTTPS_PROXY")
            .or_else(|| settings.get("env")?.get("HTTP_PROXY"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    fn fetch_api_usage(
        &self,
        api_base_url: &str,
        token: &str,
        timeout_secs: u64,
    ) -> Option<ApiUsageResponse> {
        let url = format!("{}/api/oauth/usage", api_base_url);
        let user_agent = Self::get_claude_code_version();

        let mut agent_builder = ureq::AgentBuilder::new();

        if let Some(proxy_url) = Self::get_proxy_from_settings() {
            if let Ok(proxy) = ureq::Proxy::new(&proxy_url) {
                agent_builder = agent_builder.proxy(proxy);
            }
        }

        let agent = agent_builder.build();

        let response = agent
            .get(&url)
            .set("Authorization", &format!("Bearer {}", token))
            .set("anthropic-beta", "oauth-2025-04-20")
            .set("User-Agent", &user_agent)
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .call()
            .ok()?;

        if response.status() == 200 {
            response.into_json().ok()
        } else {
            None
        }
    }
}

impl Segment for UsageSegment {
    fn collect(&self, _input: &InputData) -> Option<SegmentData> {
        let token = credentials::get_oauth_token()?;

        let config = crate::config::Config::load().ok()?;
        let segment_config = config.segments.iter().find(|s| s.id == SegmentId::Usage);

        let api_base_url = segment_config
            .and_then(|sc| sc.options.get("api_base_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("https://api.anthropic.com");

        let cache_duration = segment_config
            .and_then(|sc| sc.options.get("cache_duration"))
            .and_then(|v| v.as_u64())
            .unwrap_or(300);

        let timeout = segment_config
            .and_then(|sc| sc.options.get("timeout"))
            .and_then(|v| v.as_u64())
            .unwrap_or(2);

        let cached_data = self.load_cache();
        let use_cached = cached_data
            .as_ref()
            .map(|cache| self.is_cache_valid(cache, cache_duration))
            .unwrap_or(false);

        let cache = if use_cached {
            cached_data.unwrap()
        } else {
            match self.fetch_api_usage(api_base_url, &token, timeout) {
                Some(response) => {
                    let new_cache = ApiUsageCache {
                        five_hour_utilization: response.five_hour.as_ref().map(|p| p.utilization),
                        seven_day_utilization: response.seven_day.as_ref().map(|p| p.utilization),
                        five_hour_resets_at: response
                            .five_hour
                            .as_ref()
                            .and_then(|p| p.resets_at.clone()),
                        seven_day_resets_at: response
                            .seven_day
                            .as_ref()
                            .and_then(|p| p.resets_at.clone()),
                        cached_at: Utc::now().to_rfc3339(),
                    };
                    self.save_cache(&new_cache);
                    new_cache
                }
                None => {
                    // API failed, fall back to cached data
                    cached_data?
                }
            }
        };

        // Check if windows are expired and clean up stale data
        let five_hour_active = cache
            .five_hour_resets_at
            .as_deref()
            .map(Self::is_window_active)
            .unwrap_or(false);

        let seven_day_active = cache
            .seven_day_resets_at
            .as_deref()
            .map(Self::is_window_active)
            .unwrap_or(false);

        // If all windows are expired and we used cached data, delete stale cache
        if !five_hour_active && !seven_day_active && use_cached {
            self.delete_cache();
        }

        // Build display parts
        let mut parts = Vec::new();

        // 5-hour utilization
        if let Some(util) = cache.five_hour_utilization {
            if five_hour_active {
                let pct = util.round() as u8;
                let reset_label = cache
                    .five_hour_resets_at
                    .as_deref()
                    .and_then(Self::format_5h_reset)
                    .unwrap_or_default();
                parts.push(format!("5h{} {}%", reset_label, pct));
            }
        }

        // 7-day utilization
        if let Some(util) = cache.seven_day_utilization {
            if seven_day_active {
                let pct = util.round() as u8;
                let reset_label = cache
                    .seven_day_resets_at
                    .as_deref()
                    .and_then(Self::format_7d_reset)
                    .unwrap_or_default();
                parts.push(format!("7d{} {}%", reset_label, pct));
            }
        }

        if parts.is_empty() {
            return None;
        }

        let primary = parts.join(" · ");

        // Dynamic icon based on the most relevant active utilization
        let icon_pct = if five_hour_active {
            cache.five_hour_utilization.unwrap_or(0.0)
        } else if seven_day_active {
            cache.seven_day_utilization.unwrap_or(0.0)
        } else {
            0.0
        };
        let dynamic_icon = Self::get_circle_icon(icon_pct);

        let mut metadata = HashMap::new();
        metadata.insert("dynamic_icon".to_string(), dynamic_icon);
        if let Some(u) = cache.five_hour_utilization {
            metadata.insert("five_hour_utilization".to_string(), u.to_string());
        }
        if let Some(u) = cache.seven_day_utilization {
            metadata.insert("seven_day_utilization".to_string(), u.to_string());
        }

        Some(SegmentData {
            primary,
            secondary: String::new(),
            metadata,
        })
    }

    fn id(&self) -> SegmentId {
        SegmentId::Usage
    }
}
