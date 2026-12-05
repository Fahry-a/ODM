//! Rust port of ODM's `internal/scheduler/balancer.go` — the pure Connection
//! Balancer: connection-budget allocation across download files. Performs no
//! I/O.

use std::cmp::{max, min};

/// `DefaultMaxConnections` — the documented default for --max-connections.
pub const DEFAULT_MAX_CONNECTIONS: i32 = 32;

/// `FileInput` — one URL to be scheduled. SupportsRange is the result of the
/// range-support probe and drives allocation-time reallocation.
#[derive(Debug, Clone)]
pub struct FileInput {
    pub url: String,
    pub supports_range: bool,
}

/// `Allocation` — the Balancer's decision for a single file: how many
/// parallel connections it gets, and whether it runs immediately or waits in
/// the queue.
#[derive(Debug, Clone)]
pub struct Allocation {
    pub url: String,
    pub connections: i32,
    pub supports_range: bool,
}

/// `Plan` — the complete output of the Balancer.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// Running files, order matches distribution order.
    pub parallel: Vec<Allocation>,
    /// Waiting files.
    pub queued: Vec<Allocation>,
    /// Non-fatal warning text ("", if none).
    pub warning: String,
    /// Original -c budget (runtime balancing moves it between live tasks).
    pub connection_budget: i32,
    /// True for every batch: the budget follows the live file set.
    pub rebalance_connections: bool,
}

/// `compute` — split the `-c` budget across a bounded number of files:
///   - `-j N` caps how many files run at once; unset (0) means every URL.
///   - Each active file gets `floor(c / parallel)`, with the remainder handed
///     out one connection at a time to the first files.
///   - A file without Range support is capped at 1; the surplus is given to
///     the other active files.
///   - The live scheduler rebalances the same budget as tasks enter or leave.
pub fn compute(
    c: i32,
    files: &[FileInput],
    jobs: i32,
    max_connections: i32,
) -> Result<Plan, String> {
    let max_connections = if max_connections <= 0 {
        DEFAULT_MAX_CONNECTIONS
    } else {
        max_connections
    };
    let n = files.len();
    if n == 0 {
        return Err("no URLs provided".to_string());
    }
    if c < 1 {
        return Err("connection budget (-c) must be at least 1".to_string());
    }
    if jobs < 0 {
        return Err("jobs (-j) must not be negative".to_string());
    }

    let mut plan = Plan {
        connection_budget: c,
        ..Default::default()
    };

    // Warning when the user explicitly raised the budget above the ceiling.
    // Still proceed — the user opted in.
    if c > max_connections {
        plan.warning = format!(
            "connections above {max_connections} may get throttled/blocked by some servers"
        );
    }

    // Unset jobs means "all URLs". Cap by the budget so every active file gets
    // at least one connection, and by max_connections as the per-host ceiling.
    let jobs = if jobs == 0 { n as i32 } else { jobs };
    let parallel = max(1, min(jobs, min(n as i32, min(c, max_connections)))) as usize;
    let base = c / parallel as i32;
    let extra = c % parallel as i32;
    let mut conns: Vec<i32> = (0..parallel)
        .map(|i| base + i32::from((i as i32) < extra))
        .collect();

    // Capping non-range files frees budget; never top those files back up.
    let non_range: Vec<bool> = (0..parallel).map(|i| !files[i].supports_range).collect();
    let mut freed = 0;
    for i in 0..parallel {
        if non_range[i] && conns[i] > 1 {
            freed += conns[i] - 1;
            conns[i] = 1;
        }
    }
    if freed > 0 {
        distribute(&mut conns, freed, &non_range);
    }

    for (i, f) in files.iter().enumerate() {
        let a = Allocation {
            url: f.url.clone(),
            connections: if i < parallel { conns[i] } else { 1 },
            supports_range: f.supports_range,
        };
        if i < parallel {
            plan.parallel.push(a);
        } else {
            // Queued files start at 1; rebalance_live gives them their share
            // as soon as a slot opens.
            plan.queued.push(a);
        }
    }
    plan.rebalance_connections = n > 1;
    Ok(plan)
}

/// `distribute` — adds budget one at a time round-robin over eligible slots
/// (skip[i]==false), starting at 0 each call. Slots marked skip are never
/// topped up — this is how non-range (single-stream) files stay at their cap.
/// `budget <= 0` or an all-skipped set is a no-op; if no slot is eligible the
/// budget is left unused.
fn distribute(conns: &mut [i32], budget: i32, skip: &[bool]) {
    if budget <= 0 || conns.is_empty() {
        return;
    }
    if skip.iter().all(|s| *s) {
        return;
    }
    let mut budget = budget;
    while budget > 0 {
        let mut advanced = false;
        for i in 0..conns.len() {
            if skip[i] {
                continue;
            }
            conns[i] += 1;
            budget -= 1;
            advanced = true;
            if budget == 0 {
                break;
            }
        }
        if !advanced {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_range(n: usize) -> Vec<FileInput> {
        (0..n)
            .map(|_| FileInput {
                url: "u".into(),
                supports_range: true,
            })
            .collect()
    }

    fn total_conns(p: &Plan) -> i32 {
        p.parallel.iter().map(|a| a.connections).sum()
    }

    #[test]
    fn default_jobs_splits_budget_across_all_urls() {
        let p = compute(25, &mk_range(3), 0, 32).unwrap();
        assert_eq!(p.parallel.len(), 3);
        assert!(p.queued.is_empty());
        let got: Vec<i32> = p.parallel.iter().map(|a| a.connections).collect();
        assert_eq!(got, vec![9, 8, 8]);
        assert_eq!(total_conns(&p), 25);
    }

    #[test]
    fn jobs_limits_parallel_files_and_queues_the_rest() {
        let p = compute(25, &mk_range(3), 2, 32).unwrap();
        assert_eq!(p.parallel.len(), 2);
        assert_eq!(p.queued.len(), 1);
        let got: Vec<i32> = p.parallel.iter().map(|a| a.connections).collect();
        assert_eq!(got, vec![13, 12]);
        assert_eq!(total_conns(&p), 25);
        // Queued files start at 1 and get their share when rebalanced in.
        assert!(p.queued.iter().all(|a| a.connections == 1));
    }

    #[test]
    fn jobs_one_gives_full_budget_to_first_file() {
        let p = compute(25, &mk_range(3), 1, 32).unwrap();
        assert_eq!(p.parallel.len(), 1);
        assert_eq!(p.parallel[0].connections, 25);
        assert_eq!(p.queued.len(), 2);
    }

    #[test]
    fn single_url_gets_whole_budget() {
        let p = compute(25, &mk_range(1), 0, 32).unwrap();
        assert_eq!(p.parallel.len(), 1);
        assert_eq!(p.parallel[0].connections, 25);
        assert!(p.queued.is_empty());
    }

    #[test]
    fn jobs_above_url_count_is_clamped() {
        let p = compute(25, &mk_range(3), 99, 32).unwrap();
        assert_eq!(p.parallel.len(), 3);
        assert_eq!(total_conns(&p), 25);
    }

    #[test]
    fn budget_smaller_than_urls_caps_parallel_files() {
        let p = compute(2, &mk_range(5), 0, 32).unwrap();
        assert_eq!(p.parallel.len(), 2);
        assert_eq!(p.queued.len(), 3);
        assert!(p.parallel.iter().all(|a| a.connections == 1));
        assert_eq!(total_conns(&p), 2);
    }

    #[test]
    fn warning_when_budget_exceeds_max() {
        let p = compute(100, &mk_range(2), 0, 32).unwrap();
        assert!(!p.warning.is_empty(), "want warning for C>max");
        assert_eq!(total_conns(&p), 100);
    }

    #[test]
    fn rebalance_enabled_for_every_batch() {
        assert!(
            compute(25, &mk_range(3), 0, 32)
                .unwrap()
                .rebalance_connections
        );
        assert!(
            compute(25, &mk_range(3), 1, 32)
                .unwrap()
                .rebalance_connections
        );
    }

    #[test]
    fn non_range_capped_and_surplus_redistributed() {
        let mut files = mk_range(3);
        files[0].supports_range = false;
        let p = compute(25, &files, 3, 32).unwrap();
        assert_eq!(p.parallel[0].connections, 1);
        assert_eq!(total_conns(&p), 25);
    }

    #[test]
    fn all_non_range_leaves_surplus_unused() {
        let files: Vec<FileInput> = (0..3)
            .map(|_| FileInput {
                url: "u".into(),
                supports_range: false,
            })
            .collect();
        let p = compute(25, &files, 3, 32).unwrap();
        assert!(p.parallel.iter().all(|a| a.connections == 1));
        assert_eq!(total_conns(&p), 3);
    }

    #[test]
    fn validation_c_below_one() {
        assert!(compute(0, &mk_range(1), 0, 32).is_err());
    }

    #[test]
    fn jobs_above_budget_is_allowed() {
        // -j counts files, not connections, so it may exceed -c; the budget
        // simply caps how many files can be active at once.
        assert!(compute(4, &mk_range(8), 9, 32).is_ok());
    }
}
