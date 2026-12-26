// SPDX-License-Identifier: MPL-2.0

//! Validation of callback-owned memory views before recording their progress.

/// Accepts only the unconsumed suffix of the original view.
pub(super) fn progress(start: usize, len: usize, cursor: usize, left: usize) -> Option<usize> {
    let done = cursor.checked_sub(start)?;
    (len.checked_sub(done)? == left).then_some(done)
}

#[cfg(test)]
mod tests {
    use super::progress;

    #[test]
    fn accepts_only_suffixes_of_the_reserved_range() {
        assert_eq!(progress(100, 40, 100, 40), Some(0));
        assert_eq!(progress(100, 40, 116, 24), Some(16));
        assert_eq!(progress(100, 40, 140, 0), Some(40));
        assert_eq!(progress(100, 40, 99, 41), None);
        assert_eq!(progress(100, 40, 141, 0), None);
        assert_eq!(progress(100, 40, 116, 25), None);
        assert_eq!(progress(100, 40, usize::MAX, 40), None);
    }
}
