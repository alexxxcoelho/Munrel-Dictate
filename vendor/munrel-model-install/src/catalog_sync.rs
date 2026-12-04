// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! What happens to local rows when a product catalogue is refreshed.
//!
//! The gateway's answer is the whole truth about what may be *offered*: a row
//! it no longer serves disappears from the catalogue, and an empty answer
//! empties it. But a model already installed from a row that disappeared must
//! not vanish with it (the files are on disk, the user may still use or remove
//! them): such rows are kept apart as *retired* ("no longer in the catalogue"),
//! never offered for download again.
//!
//! Generic over the host's row type so each product keeps its own wire format.

/// The rows to keep as retired after a refresh: those of `previous` (the last
/// catalogue) and `retired` (rows already retired) that `fresh` no longer
/// contains and that are still installed. A row served again stops being
/// retired. Order: previous catalogue order, then older retired rows; no
/// duplicates.
pub fn retired_after_refresh<T: Clone>(
    previous: &[T],
    retired: &[T],
    fresh: &[T],
    id: impl Fn(&T) -> &str,
    installed: impl Fn(&str) -> bool,
) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for row in previous.iter().chain(retired) {
        let row_id = id(row);
        let served = fresh.iter().any(|candidate| id(candidate) == row_id);
        let seen = out.iter().any(|kept| id(kept) == row_id);
        if !served && !seen && installed(row_id) {
            out.push(row.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(rows: &[&'static str]) -> Vec<&'static str> {
        rows.to_vec()
    }

    fn run(
        previous: &[&'static str],
        retired: &[&'static str],
        fresh: &[&'static str],
        installed: &[&str],
    ) -> Vec<&'static str> {
        retired_after_refresh(
            &ids(previous),
            &ids(retired),
            &ids(fresh),
            |row| row,
            |id| installed.contains(&id),
        )
    }

    #[test]
    fn a_vanished_row_is_retired_only_when_installed() {
        assert_eq!(
            run(&["a", "b", "c"], &[], &["a"], &["b"]),
            ["b"],
            "c was never installed: simply gone"
        );
    }

    #[test]
    fn an_empty_answer_retires_every_installed_row_and_drops_the_rest() {
        assert_eq!(run(&["a", "b"], &[], &[], &["a", "b"]), ["a", "b"]);
        assert_eq!(run(&["a", "b"], &[], &[], &[]), Vec::<&str>::new());
    }

    #[test]
    fn a_row_served_again_is_no_longer_retired() {
        assert_eq!(run(&[], &["a"], &["a"], &["a"]), Vec::<&str>::new());
    }

    #[test]
    fn retired_rows_stay_retired_until_removed_and_never_duplicate() {
        assert_eq!(run(&["b"], &["a", "b"], &[], &["a", "b"]), ["b", "a"]);
        assert_eq!(
            run(&[], &["a"], &[], &[]),
            Vec::<&str>::new(),
            "removed from disk: forgotten"
        );
    }
}
