// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use crate::TimedWord;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AlignmentConfig {
    pub max_start_delta_samples: u64,
    pub max_end_delta_samples: u64,
    /// Intersection divided by the shorter word duration.
    pub min_overlap_ratio: f32,
}

impl Default for AlignmentConfig {
    fn default() -> Self {
        Self {
            max_start_delta_samples: 2_400,
            max_end_delta_samples: 2_400,
            min_overlap_ratio: 0.35,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Alignment {
    /// Indices representing the same lexical occurrence, in time order.
    pub matches: Vec<(usize, usize)>,
    pub left_unmatched: Vec<usize>,
    pub right_unmatched: Vec<usize>,
}

impl Alignment {
    pub fn right_match(&self, right: usize) -> Option<usize> {
        self.matches
            .iter()
            .find_map(|(left, candidate)| (*candidate == right).then_some(*left))
    }
}

/// Dynamic-programming sequence alignment. Lexical identity alone is insufficient:
/// absolute timing distinguishes a spoken repetition from a duplicated overlap token.
pub fn align_words(left: &[TimedWord], right: &[TimedWord], config: AlignmentConfig) -> Alignment {
    let columns = right.len() + 1;
    let mut costs = vec![0.0_f32; (left.len() + 1) * columns];
    let mut steps = vec![Step::Done; costs.len()];
    for row in 1..=left.len() {
        costs[row * columns] = row as f32;
        steps[row * columns] = Step::Delete;
    }
    for column in 1..=right.len() {
        costs[column] = column as f32;
        steps[column] = Step::Insert;
    }

    for row in 1..=left.len() {
        for column in 1..=right.len() {
            let index = row * columns + column;
            let delete = costs[(row - 1) * columns + column] + 1.0;
            let insert = costs[row * columns + column - 1] + 1.0;
            let mut best = if delete <= insert {
                (delete, Step::Delete)
            } else {
                (insert, Step::Insert)
            };
            if same_occurrence(&left[row - 1], &right[column - 1], config) {
                let matched = costs[(row - 1) * columns + column - 1]
                    + temporal_distance(&left[row - 1], &right[column - 1]);
                if matched <= best.0 {
                    best = (matched, Step::Match);
                }
            }
            costs[index] = best.0;
            steps[index] = best.1;
        }
    }

    let (mut row, mut column) = (left.len(), right.len());
    let mut alignment = Alignment::default();
    while row > 0 || column > 0 {
        match steps[row * columns + column] {
            Step::Match => {
                alignment.matches.push((row - 1, column - 1));
                row -= 1;
                column -= 1;
            }
            Step::Delete => {
                alignment.left_unmatched.push(row - 1);
                row -= 1;
            }
            Step::Insert => {
                alignment.right_unmatched.push(column - 1);
                column -= 1;
            }
            Step::Done => break,
        }
    }
    alignment.matches.reverse();
    alignment.left_unmatched.reverse();
    alignment.right_unmatched.reverse();
    alignment
}

pub(crate) fn same_occurrence(
    left: &TimedWord,
    right: &TimedWord,
    config: AlignmentConfig,
) -> bool {
    if left.normalized() != right.normalized() {
        return false;
    }
    let intersection = left.span.intersection_len(right.span);
    let shorter = left.span.len().min(right.span.len());
    let overlap = if shorter == 0 {
        0.0
    } else {
        intersection as f32 / shorter as f32
    };
    overlap >= config.min_overlap_ratio
        || (left.span.start.abs_diff(right.span.start) <= config.max_start_delta_samples
            && left.span.end.abs_diff(right.span.end) <= config.max_end_delta_samples)
}

fn temporal_distance(left: &TimedWord, right: &TimedWord) -> f32 {
    let union = left
        .span
        .end
        .max(right.span.end)
        .saturating_sub(left.span.start.min(right.span.start));
    if union == 0 {
        return 0.0;
    }
    let intersection = left.span.intersection_len(right.span);
    (1.0 - intersection as f32 / union as f32).min(0.95)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Done,
    Match,
    Delete,
    Insert,
}
