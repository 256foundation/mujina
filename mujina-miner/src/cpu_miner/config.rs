//! Configuration for CPU miner.
//!
//! Parses environment variables to configure the CPU mining backend.

/// CPU miner configuration parsed from environment variables.
#[derive(Debug, Clone)]
pub struct CpuMinerConfig {
    /// Number of mining threads to spawn.
    pub thread_count: usize,

    /// Target CPU duty cycle percentage (1-100).
    ///
    /// Controls duty cycling: at 80%, each thread hashes for 800ms then
    /// sleeps for 200ms per second. Useful for avoiding alerts on cloud
    /// instances that monitor for sustained CPU usage.
    pub duty_percent: u8,

    /// Initial nonce value for each new task (default: 0).
    pub start_nonce: u32,
}

impl CpuMinerConfig {
    /// Parse configuration from environment variables.
    ///
    /// Returns `Some(config)` if `MUJINA_CPUMINER_THREADS` is set,
    /// `None` otherwise.
    ///
    /// # Environment Variables
    ///
    /// - `MUJINA_CPUMINER_THREADS`: Number of threads (presence enables CPU mining)
    /// - `MUJINA_CPUMINER_DUTY`: Duty cycle % (default: 50, clamped to 1-100)
    /// - `MUJINA_CPUMINER_START_NONCE`: Initial nonce, decimal or `0x` hex (default: 0)
    pub fn from_env() -> Option<Self> {
        let thread_count = std::env::var("MUJINA_CPUMINER_THREADS")
            .ok()
            .and_then(|s| s.parse().ok())?;

        let duty_percent = std::env::var("MUJINA_CPUMINER_DUTY")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50)
            .clamp(1, 100);

        let start_nonce = std::env::var("MUJINA_CPUMINER_START_NONCE")
            .ok()
            .and_then(|s| parse_nonce(&s))
            .unwrap_or(0);

        Some(Self {
            thread_count,
            duty_percent,
            start_nonce,
        })
    }
}

fn parse_nonce(s: &str) -> Option<u32> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn test_from_env_disabled_when_not_set() {
        // SAFETY: Test runs serially, no concurrent env access
        unsafe { std::env::remove_var("MUJINA_CPUMINER_THREADS") };

        let config = CpuMinerConfig::from_env();
        assert!(config.is_none());
    }

    #[test]
    #[serial]
    fn test_duty_clamped_to_valid_range() {
        // SAFETY: Test runs serially, no concurrent env access
        unsafe {
            // Upper bound: 150 -> 100
            std::env::set_var("MUJINA_CPUMINER_THREADS", "99");
            std::env::set_var("MUJINA_CPUMINER_DUTY", "150");
        }
        if let Some(config) = CpuMinerConfig::from_env() {
            assert_eq!(config.duty_percent, 100);
        }

        // SAFETY: Test runs serially, no concurrent env access
        unsafe {
            // Lower bound: 0 -> 1
            std::env::set_var("MUJINA_CPUMINER_THREADS", "99");
            std::env::set_var("MUJINA_CPUMINER_DUTY", "0");
        }
        if let Some(config) = CpuMinerConfig::from_env() {
            assert_eq!(config.duty_percent, 1);
        }
    }

    #[test]
    #[serial]
    fn test_start_nonce_parsing() {
        // SAFETY: Test runs serially, no concurrent env access
        unsafe {
            std::env::set_var("MUJINA_CPUMINER_THREADS", "1");
            std::env::remove_var("MUJINA_CPUMINER_START_NONCE");
        }
        assert_eq!(CpuMinerConfig::from_env().unwrap().start_nonce, 0);

        for (raw, expected) in [
            ("42", 42),
            ("0xd69f0000", 0xd69f_0000),
            ("0XFF05FB02", 0xff05_fb02),
            ("  0x1234  ", 0x1234),
            ("not-a-nonce", 0),
        ] {
            // SAFETY: Test runs serially, no concurrent env access
            unsafe { std::env::set_var("MUJINA_CPUMINER_START_NONCE", raw) };
            assert_eq!(
                CpuMinerConfig::from_env().unwrap().start_nonce,
                expected,
                "raw={raw}"
            );
        }

        // SAFETY: Test runs serially, no concurrent env access
        unsafe {
            std::env::remove_var("MUJINA_CPUMINER_START_NONCE");
            std::env::remove_var("MUJINA_CPUMINER_THREADS");
        }
    }
}
