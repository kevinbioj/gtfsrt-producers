const SKIPPED_RUN_COST: i64 = 60;
const UNMATCHED_TRAIN_COST: i64 = 600;

struct Step {
    cost: i64,
    previous: Option<(usize, usize)>,
}

pub fn match_in_order(costs: &[Vec<Option<i64>>]) -> Vec<Option<usize>> {
    let mut steps: Vec<Vec<Option<Step>>> = Vec::with_capacity(costs.len());
    for (train, row) in costs.iter().enumerate() {
        let line = row.iter().enumerate().map(|(run, cost)| Some(reach(&steps, train, run, (*cost)?))).collect();
        steps.push(line);
    }

    let mut matches = vec![None; costs.len()];
    let mut current = None;
    let mut lowest = i64::MAX;
    for (train, line) in steps.iter().enumerate() {
        for (run, step) in line.iter().enumerate() {
            let Some(step) = step else { continue };
            let cost = step.cost + UNMATCHED_TRAIN_COST * (costs.len() - train - 1) as i64;
            if cost < lowest {
                lowest = cost;
                current = Some((train, run));
            }
        }
    }
    while let Some((train, run)) = current {
        matches[train] = Some(run);
        current = steps[train][run].as_ref().and_then(|step| step.previous);
    }
    matches
}

fn reach(steps: &[Vec<Option<Step>>], train: usize, run: usize, cost: i64) -> Step {
    let mut best = Step { cost: UNMATCHED_TRAIN_COST * train as i64, previous: None };
    for (previous_train, line) in steps.iter().enumerate() {
        for (previous_run, step) in line.iter().enumerate().take(run) {
            let Some(step) = step else { continue };
            let cost = step.cost
                + SKIPPED_RUN_COST * (run - previous_run - 1) as i64
                + UNMATCHED_TRAIN_COST * (train - previous_train - 1) as i64;
            if cost < best.cost {
                best = Step { cost, previous: Some((previous_train, previous_run)) };
            }
        }
    }
    Step { cost: best.cost + cost, ..best }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(trains: &[i64], runs: &[i64]) -> Vec<Option<usize>> {
        let costs: Vec<Vec<_>> =
            trains.iter().map(|train| runs.iter().map(|run| Some((train - run).abs())).collect()).collect();
        match_in_order(&costs)
    }

    #[test]
    fn matches_each_train_to_its_own_run() {
        assert_eq!(matches(&[10, 210, 410], &[0, 200, 400, 600]), [Some(0), Some(1), Some(2)]);
        assert_eq!(matches(&[10, 20, 30], &[0]).iter().flatten().count(), 1);
        assert!(matches(&[], &[0]).is_empty());
        assert_eq!(matches(&[10], &[]), [None]);
    }

    #[test]
    fn prefers_late_trains_over_a_skipped_run() {
        assert_eq!(matches(&[120, 310, 405], &[0, 200, 400]), [Some(0), Some(1), Some(2)]);
    }
}
