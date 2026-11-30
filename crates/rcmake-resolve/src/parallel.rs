//! Bounded parallel chunk execution with deterministic output order.
//!
//! On `wasm32` targets, all helpers run serially without spawning threads.

/// Minimum number of targets before parallelizing per-target resolution or lowering.
pub(crate) const TARGET_PARALLEL_THRESHOLD: usize = 16;

/// Maximum worker threads for resolution and lowering. Four keeps memory use
/// bounded and matches the performance cores of small Apple silicon machines,
/// so that no worker waits on an efficiency core.
pub(crate) const MAX_WORKERS: usize = 4;

/// Minimum number of items for each worker. A worker thread costs a spawn and
/// its own memo, so a small batch gets fewer workers.
#[cfg(not(target_arch = "wasm32"))]
const MIN_ITEMS_PER_WORKER: usize = 8;

/// Choose the worker count for `item_count` items, capped at `max_workers`.
///
/// Returns `1` when below `threshold` or on `wasm32`. Each worker gets at
/// least [`MIN_ITEMS_PER_WORKER`] items.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn worker_count(item_count: usize, threshold: usize, max_workers: usize) -> usize {
    if item_count < threshold || max_workers <= 1 {
        return 1;
    }
    static AVAILABLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let available = *AVAILABLE.get_or_init(|| {
        std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
    });
    available
        .min(max_workers)
        .min(item_count / MIN_ITEMS_PER_WORKER)
        .max(1)
}

/// Choose the worker count on `wasm32` (always `1`).
#[cfg(target_arch = "wasm32")]
pub(crate) fn worker_count(_item_count: usize, _threshold: usize, _max_workers: usize) -> usize {
    1
}

/// Return the end index of each of at most `parts` contiguous, non-empty
/// chunks of `items`, so that each chunk has about the same total weight.
///
/// Each item weighs at least `1`. The last end index is `items.len()`.
#[cfg(any(not(target_arch = "wasm32"), test))]
fn weighted_ends<T>(items: &[T], parts: usize, weight: impl Fn(&T) -> usize) -> Vec<usize> {
    let weights: Vec<u128> = items
        .iter()
        .map(|item| weight(item).max(1) as u128)
        .collect();
    let total: u128 = weights.iter().sum();
    let parts = parts.clamp(1, items.len().max(1));
    let mut ends = Vec::with_capacity(parts);
    let mut remaining = total;
    let mut chunk = 0_u128;
    for (index, item_weight) in weights.iter().enumerate() {
        chunk += item_weight;
        // The chunks still open, this one included.
        let open = (parts - ends.len()) as u128;
        if open <= 1 {
            break;
        }
        let items_left = items.len() - index - 1;
        let parts_left = parts - ends.len() - 1;
        if items_left >= parts_left
            && (chunk >= remaining.div_ceil(open) || items_left == parts_left)
        {
            ends.push(index + 1);
            remaining -= chunk;
            chunk = 0;
        }
    }
    ends.push(items.len());
    ends
}

/// Process `items` in contiguous chunks across up to `workers` threads, returning
/// chunk outputs in exact input chunk order. All chunks have about the same
/// number of items.
///
/// Falls back to running a chunk synchronously on the caller thread if thread
/// creation fails.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn map_chunks<T, R, F>(items: &[T], workers: usize, process: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&[T]) -> R + Sync,
{
    map_weighted_chunks(items, workers, |_| 1, process)
}

/// Process `items` in contiguous chunks across up to `workers` threads, returning
/// chunk outputs in exact input chunk order. Each chunk has about the same
/// total `weight`, so that the workers finish at about the same time.
///
/// Falls back to running a chunk synchronously on the caller thread if thread
/// creation fails.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn map_weighted_chunks<T, R, W, F>(
    items: &[T],
    workers: usize,
    weight: W,
    process: F,
) -> Vec<R>
where
    T: Sync,
    R: Send,
    W: Fn(&T) -> usize,
    F: Fn(&[T]) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    if workers <= 1 || items.len() <= 1 {
        return vec![process(items)];
    }
    let mut start = 0;
    let chunks: Vec<&[T]> = weighted_ends(items, workers, weight)
        .into_iter()
        .filter_map(|end| {
            let chunk = items.get(start..end);
            start = end;
            chunk
        })
        .collect();
    let slots: Vec<std::sync::Mutex<Option<R>>> =
        std::iter::repeat_with(|| std::sync::Mutex::new(None))
            .take(chunks.len())
            .collect();
    let process_ref = &process;
    if let (Some((&first_chunk, rest_chunks)), Some((first_slot, rest_slots))) =
        (chunks.split_first(), slots.split_first())
    {
        std::thread::scope(|scope| {
            for (&chunk, slot) in rest_chunks.iter().zip(rest_slots.iter()) {
                if std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        *slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(process_ref(chunk));
                    })
                    .is_err()
                {
                    *slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(process_ref(chunk));
                }
            }
            *first_slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(process_ref(first_chunk));
        });
    }
    slots
        .into_iter()
        .filter_map(|slot| {
            slot.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .collect()
}

/// Process `items` serially on `wasm32`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn map_chunks<T, R, F>(items: &[T], _workers: usize, process: F) -> Vec<R>
where
    F: Fn(&[T]) -> R,
{
    if items.is_empty() {
        return Vec::new();
    }
    vec![process(items)]
}

/// Process `items` serially on `wasm32`.
#[cfg(target_arch = "wasm32")]
pub(crate) fn map_weighted_chunks<T, R, W, F>(
    items: &[T],
    workers: usize,
    _weight: W,
    process: F,
) -> Vec<R>
where
    W: Fn(&T) -> usize,
    F: Fn(&[T]) -> R,
{
    map_chunks(items, workers, process)
}

#[cfg(test)]
mod tests {
    use super::weighted_ends;

    #[test]
    fn weighted_chunks_balance_the_total_weight() {
        let unit = [(); 10];
        assert_eq!(weighted_ends(&unit, 4, |_| 1), [3, 6, 8, 10]);
        assert_eq!(weighted_ends(&unit, 1, |_| 1), [10]);
        // One heavy item gets a chunk of its own.
        let weights = [40, 1, 1, 1, 1, 1, 1, 1, 1, 1];
        assert_eq!(weighted_ends(&weights, 4, |w| *w), [1, 4, 7, 10]);
        // Each chunk keeps at least one item.
        let heavy_tail = [1, 1, 1, 100];
        assert_eq!(weighted_ends(&heavy_tail, 4, |w| *w), [1, 2, 3, 4]);
        // More parts than items gives one chunk for each item.
        assert_eq!(weighted_ends(&[5, 5], 4, |w| *w), [1, 2]);
        assert_eq!(weighted_ends::<usize>(&[], 4, |w| *w), [0]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn small_batches_get_fewer_workers_and_outputs_keep_input_order() {
        assert_eq!(super::worker_count(15, 16, 4), 1);
        assert!(super::worker_count(16, 16, 4) <= 2);
        assert!(super::worker_count(1_000, 16, 4) <= 4);
        let items: Vec<usize> = (0..100).collect();
        let chunks = super::map_weighted_chunks(&items, 4, |item| item % 7, <[usize]>::to_vec);
        assert!(chunks.len() <= 4);
        assert_eq!(chunks.concat(), items);
    }
}
