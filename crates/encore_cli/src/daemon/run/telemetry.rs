//! The run's sampling from `[run.telemetry.sampling]`.

use encore_runtimecfg::sampling::Head;

/// A run's sampling: head for every service's runtime config.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSampling {
    pub head: Head,
}

/// v1's: every trace is recorded.
impl Default for RunSampling {
    fn default() -> Self {
        RunSampling {
            head: Head::RECORD_ALL,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_trace_is_recorded_by_default() {
        assert_eq!(RunSampling::default().head.default_ratio(), 1.0);
    }
}
