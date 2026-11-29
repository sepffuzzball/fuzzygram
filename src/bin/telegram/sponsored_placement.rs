//! Places an ordered roster against ordinary timeline rows. Pending media
//! retains its slot so a later ready ad cannot take its position.

/// Return `(roster_index, ordinary_rows_before)` for eligible timeline slots.
/// `ordinary_rows` counts Telegram messages, not loading indicators, date
/// headers, pending local sends, or other sponsored rows.
pub(crate) fn slots(
    ordinary_rows: usize,
    roster_len: usize,
    messages_between: i32,
) -> impl Iterator<Item = (usize, usize)> {
    (0..roster_len).map_while(move |index| {
        if messages_between == 0 {
            return (index == 0).then_some((index, ordinary_rows));
        }
        let gap = usize::try_from(messages_between).ok()?;
        let before = index.checked_add(1)?.checked_mul(gap)?;
        (before <= ordinary_rows).then_some((index, before))
    })
}

#[cfg(test)]
mod tests {
    use super::slots;

    #[test]
    fn zero_places_at_most_one_after_all_ordinary_messages() {
        assert_eq!(slots(31, 5, 0).collect::<Vec<_>>(), [(0, 31)]);
        assert_eq!(slots(0, 1, 0).collect::<Vec<_>>(), [(0, 0)]);
        assert_eq!(slots(31, 0, 0).count(), 0);
    }

    #[test]
    fn positive_spacing_uses_the_full_roster_and_fits_loaded_history() {
        assert_eq!(
            slots(23, 10, 7).collect::<Vec<_>>(),
            [(0, 7), (1, 14), (2, 21)]
        );
        // Index 1 remains at 14 even if media for index 0 isn't ready.
        assert_eq!(slots(23, 10, 7).nth(1), Some((1, 14)));
        assert_eq!(slots(6, 10, 7).count(), 0);
        assert_eq!(slots(23, 10, -1).count(), 0);
    }
}
