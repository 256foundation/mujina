//! Configuration for CPU miner.
//!
//! Parses environment variables to configure the CPU mining backend.

/// CPU miner configuration parsed from environment variables.
///
/// Controls only whether to mine, the thread count, and the starting
/// nonce. Per-thread duty cycle is a systree setting so clients can
/// change it while the miner runs.
#[derive(Debug, Clone)]
pub struct CpuMinerConfig {
    /// Number of mining threads to spawn.
    pub thread_count: usize,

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
    /// - `MUJINA_CPUMINER_START_NONCE`: Initial nonce, decimal or `0x` hex (default: 0)
    pub fn from_env() -> Option<Self> {
        let thread_count = std::env::var("MUJINA_CPUMINER_THREADS")
            .ok()
            .and_then(|s| s.parse().ok())?;

        let start_nonce = std::env::var("MUJINA_CPUMINER_START_NONCE")
            .ok()
            .and_then(|s| parse_nonce(&s))
            .unwrap_or(0);

        Some(Self {
            thread_count,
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
    fn test_thread_count_comes_from_the_environment() {
        // SAFETY: Test runs serially, no concurrent env access
        unsafe { std::env::set_var("MUJINA_CPUMINER_THREADS", "99") };

        let config = CpuMinerConfig::from_env().expect("the variable is set");
        assert_eq!(config.thread_count, 99);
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
