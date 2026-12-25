pub fn pairwise_ordered(
    constraints: impl IntoIterator<Item = (Option<usize>, Option<usize>)>,
) -> bool {
    constraints.into_iter().all(|(before, after)| {
        before
            .zip(after)
            .is_some_and(|(before, after)| before < after)
    })
}
