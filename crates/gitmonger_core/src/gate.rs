//! Direct, serial gate execution and reachability evidence.

mod api;
pub mod cache;
pub mod languages;
mod options;
pub mod probe;
pub mod process;
pub mod rust;
pub mod session;

pub use api::{argv_hash, exit_code};
pub use options::{CacheMode, GateOptions, GateStage};

#[cfg(test)]
mod tests {
    use super::GateStage;
    use crate::{Finding, Severity};

    #[test]
    fn baseline_failure_is_not_attributed_to_a_unit() {
        let stage = GateStage::Base;
        assert_eq!(stage.unit(), None);
        let finding = Finding {
            code: stage.failure_code().into(),
            severity: Severity::Error,
            path: None,
            unit: stage.unit(),
            message: "base command failed".into(),
        };
        assert_eq!(super::exit_code(&[finding]), 5);
    }

    #[test]
    fn unit_failures_are_gate_errors_and_unprobed_warnings_are_successful() {
        let mut finding = Finding {
            code: "gate.unprobed".into(),
            severity: Severity::Warn,
            path: Some("source.unknown".into()),
            unit: Some(2),
            message: "no probe".into(),
        };
        assert_eq!(super::exit_code(&[finding.clone()]), 0);
        finding.code = GateStage::Unit { unit: 2 }.failure_code().into();
        finding.severity = Severity::Error;
        assert_eq!(super::exit_code(&[finding]), 3);
    }

    #[test]
    fn cache_identity_preserves_argument_boundaries_and_empty_arguments() {
        let joined = super::argv_hash(&["gate".into(), "a b".into()]).expect("argv");
        let split = super::argv_hash(&["gate".into(), "a".into(), "b".into()]).expect("argv");
        let empty = super::argv_hash(&["gate".into(), String::new()]).expect("argv");
        let absent = super::argv_hash(&["gate".into()]).expect("argv");
        assert_ne!(joined, split);
        assert_ne!(empty, absent);
        assert!(super::argv_hash(&[]).is_err());
        assert!(super::argv_hash(&["gate".into(), "a\0b".into()]).is_err());
    }
}
