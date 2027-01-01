//! Defines retry policy for one logical model call.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::ModelCycleFailure;

pub(super) const MAX_MODEL_RETRIES: u32 = 8;
const BASE_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

pub(super) fn should_retry(failure: &ModelCycleFailure, retries: u32) -> bool {
    failure.retryable && retries < MAX_MODEL_RETRIES
}

/// 第 `retries` 次重试（从 1 开始）前的等待时间。
///
/// 上游 503 时主回合与子智能体会同时失败，固定 5 秒会让它们在同一秒一起重发：
/// 实测 14 个回合在 5 分钟内打出了 126 次失败请求。改为 5 秒起步的指数退避
/// （封顶 60 秒）并叠加 ±20% 抖动，把并发重试错开。
pub(super) fn retry_delay(retries: u32) -> Duration {
    let exponent = retries.saturating_sub(1).min(4);
    let base_ms = BASE_RETRY_DELAY.as_millis() as u64 * (1_u64 << exponent);
    let capped_ms = base_ms.min(MAX_RETRY_DELAY.as_millis() as u64);
    let spread = (capped_ms / 5) as i64;
    let jitter = jitter_offset(spread * 2 + 1) - spread;
    Duration::from_millis((capped_ms as i64 + jitter).max(1000) as u64)
}

fn jitter_offset(span: i64) -> i64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    i64::from(nanos) % span.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::{ModelCycleFailure, RunFailure};

    fn failure(retryable: bool) -> ModelCycleFailure {
        ModelCycleFailure {
            failure: RunFailure::Provider("failed".into()),
            partial_text: String::new(),
            partial_reasoning: String::new(),
            usage: None,
            retryable,
        }
    }

    #[test]
    fn permits_eight_retries_after_the_initial_attempt() {
        let retryable = failure(true);
        for retries in 0..MAX_MODEL_RETRIES {
            assert!(should_retry(&retryable, retries));
        }
        assert!(!should_retry(&retryable, MAX_MODEL_RETRIES));
    }

    #[test]
    fn terminal_failures_never_retry() {
        assert!(!should_retry(&failure(false), 0));
    }

    #[test]
    fn retry_delay_backs_off_exponentially_and_caps() {
        let within = |attempt: u32, min_ms: u64, max_ms: u64| {
            let delay = retry_delay(attempt).as_millis() as u64;
            assert!(
                (min_ms..=max_ms).contains(&delay),
                "attempt {attempt} delay {delay}ms not in {min_ms}..={max_ms}ms"
            );
        };
        // 5s、10s、20s、40s 各带 ±20% 抖动。
        within(1, 4_000, 6_000);
        within(2, 8_000, 12_000);
        within(3, 16_000, 24_000);
        within(4, 32_000, 48_000);
        // 第 5 次起封顶 60 秒。
        within(5, 48_000, 72_000);
        within(8, 48_000, 72_000);
    }
}
