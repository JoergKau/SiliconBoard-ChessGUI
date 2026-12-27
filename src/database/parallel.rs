//! Spreading work on many games over the processor's cores.

/// Threads for database work. Two cores stay free for the window and for
/// whatever else is running, and more than twelve only wait for the disk.
pub fn workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |cores| cores.get().saturating_sub(2))
        .clamp(1, 12)
}

/// Apply `work` to every item on all [`workers`]. The results keep the order
/// of the items.
pub fn map<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let share = items.len().div_ceil(workers()).max(1);
    if items.len() <= 64 {
        return items.iter().map(work).collect();
    }
    let work = &work;
    std::thread::scope(|scope| {
        let threads: Vec<_> = items
            .chunks(share)
            .map(|part| scope.spawn(move || part.iter().map(work).collect::<Vec<R>>()))
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| match thread.join() {
                Ok(results) => results,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_keep_the_order_of_the_items() {
        let items: Vec<u32> = (0..10_000).collect();
        let doubled = map(&items, |item| item * 2);
        assert!(doubled.iter().enumerate().all(|(i, d)| *d == i as u32 * 2));
        assert!(map(&[] as &[u32], |item| *item).is_empty());
    }
}
