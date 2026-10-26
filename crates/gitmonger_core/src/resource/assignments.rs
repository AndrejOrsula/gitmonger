use super::limits::{MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES};
use crate::Plan;

/// Check the borrowed assignments before a checker clones or indexes them.
pub(crate) fn plan_assignment_error(plan: &Plan) -> Option<&'static str> {
    plan_assignment_error_with_limits(plan, MAX_PLAN_ASSIGNMENTS, MAX_PLAN_PATH_BYTES)
}

fn plan_assignment_error_with_limits(
    plan: &Plan,
    max_assignments: usize,
    max_path_bytes: usize,
) -> Option<&'static str> {
    let mut assignments = 0usize;
    let mut path_bytes = 0usize;
    for unit in &plan.units {
        for path in &unit.paths {
            if let Some(error) = account_plan_assignment(
                &mut assignments,
                &mut path_bytes,
                path.len(),
                max_assignments,
                max_path_bytes,
            ) {
                return Some(error);
            }
        }
        for hunk in &unit.hunks {
            if let Some(error) = account_plan_assignment(
                &mut assignments,
                &mut path_bytes,
                hunk.path.len(),
                max_assignments,
                max_path_bytes,
            ) {
                return Some(error);
            }
        }
    }
    None
}

fn account_plan_assignment(
    assignments: &mut usize,
    path_bytes: &mut usize,
    path_len: usize,
    max_assignments: usize,
    max_path_bytes: usize,
) -> Option<&'static str> {
    let Some(next_assignments) = assignments.checked_add(1) else {
        return Some("plan assignment count overflow");
    };
    *assignments = next_assignments;
    let Some(next_path_bytes) = path_bytes.checked_add(path_len) else {
        return Some("plan assignment path text overflow");
    };
    *path_bytes = next_path_bytes;
    if *assignments > max_assignments || *path_bytes > max_path_bytes {
        const _: () = assert!(
            MAX_PLAN_ASSIGNMENTS == 1_000_000 && MAX_PLAN_PATH_BYTES == 64 * 1024 * 1024,
            "the message below spells the plan assignment limits"
        );
        Some("plan exceeds one million assignments or 64 MiB of assignment path text")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::plan_assignment_error_with_limits;
    use crate::model::{Hunk, Meta, Plan, Policy, Timestamps, Unit};

    fn plan(paths: &[&str], hunks: &[&str]) -> Plan {
        Plan {
            meta: Meta {
                target: String::from("target"),
                base: String::from("base"),
                timestamps: Timestamps::Preserve,
                schedule: None,
            },
            policy: Policy::default(),
            units: vec![Unit {
                message: String::from("message"),
                body: None,
                paths: paths.iter().map(|path| String::from(*path)).collect(),
                hunks: hunks
                    .iter()
                    .map(|path| Hunk {
                        path: String::from(*path),
                        index: 1,
                        fingerprint: String::from("12345678"),
                        lines: None,
                    })
                    .collect(),
            }],
        }
    }

    #[test]
    fn assignment_and_path_byte_limits_are_inclusive() {
        let exact = plan(&["ab"], &["c"]);
        assert_eq!(plan_assignment_error_with_limits(&exact, 2, 3), None);
        assert_eq!(
            plan_assignment_error_with_limits(&exact, 1, 3),
            Some("plan exceeds one million assignments or 64 MiB of assignment path text")
        );
        assert_eq!(
            plan_assignment_error_with_limits(&exact, 2, 2),
            Some("plan exceeds one million assignments or 64 MiB of assignment path text")
        );
    }
}
