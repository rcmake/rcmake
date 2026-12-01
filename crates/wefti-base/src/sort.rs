// SPDX-License-Identifier: MIT OR Apache-2.0

//! Code-size-friendly sorting helpers that avoid monomorphization bloat.
//!
//! `slice::sort_by` generates a full copy of Rust's sort code for each element type
//! and each closure type. That adds over 1 MiB of duplicated machine code across the
//! workspace. These helpers sort a list of `usize` indices through a trait-object
//! comparator. The binary then holds one copy of the sort code for stable sorts and
//! one copy for unstable sorts. A small in-place permutation step moves the elements.
//!
//! Use these helpers for cold paths only. Hot paths keep `slice::sort_by`.

use std::cmp::Ordering;

/// Return the indices `0..len` in the order that `cmp` defines.
///
/// `cmp` receives two indices and compares the elements that they name.
/// A stable sort keeps the original order of equal elements.
#[inline(never)]
#[must_use]
pub fn sort_indices(
    len: usize,
    stable: bool,
    cmp: &mut dyn FnMut(usize, usize) -> Ordering,
) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..len).collect();
    if stable {
        indices.sort_by(|&a, &b| cmp(a, b));
    } else {
        indices.sort_unstable_by(|&a, &b| cmp(a, b));
    }
    indices
}

/// Move the elements of `slice` into the order that `perm` defines.
///
/// After the call, `slice[i]` holds the element that was at `slice[perm[i]]`.
/// The call overwrites `perm` with the identity permutation.
/// If `perm` is not a valid permutation of `slice`, the call leaves the slice
/// in an unspecified order and never panics.
pub fn apply_permutation<T>(slice: &mut [T], perm: &mut [usize]) {
    let len = slice.len();
    if perm.len() != len {
        return;
    }
    for start in 0..len {
        let mut current = start;
        while let Some(slot) = perm.get_mut(current) {
            let next = std::mem::replace(slot, current);
            if next == start || next >= len || next == current {
                break;
            }
            slice.swap(current, next);
            current = next;
        }
    }
}

fn sorted_by<T>(slice: &mut [T], stable: bool, cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    if slice.len() < 2 {
        return;
    }
    let mut perm = sort_indices(
        slice.len(),
        stable,
        &mut |a, b| match (slice.get(a), slice.get(b)) {
            (Some(left), Some(right)) => cmp(left, right),
            _ => Ordering::Equal,
        },
    );
    apply_permutation(slice, &mut perm);
}

/// Stable sort using a dynamically dispatched comparator to avoid closure monomorphization.
#[inline(never)]
pub fn sort_by_dyn<T>(slice: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    sorted_by(slice, true, cmp);
}

/// Unstable sort using a dynamically dispatched comparator to avoid closure monomorphization.
#[inline(never)]
pub fn sort_unstable_by_dyn<T>(slice: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    sorted_by(slice, false, cmp);
}

/// Stable sort by a key. The comparator layer stays non-generic.
pub fn sort_by_key_dyn<T, K: Ord>(slice: &mut [T], mut key: impl FnMut(&T) -> K) {
    sort_by_dyn(slice, &mut |left, right| key(left).cmp(&key(right)));
}

/// Unstable sort by a key. The comparator layer stays non-generic.
pub fn sort_unstable_by_key_dyn<T, K: Ord>(slice: &mut [T], mut key: impl FnMut(&T) -> K) {
    sort_unstable_by_dyn(slice, &mut |left, right| key(left).cmp(&key(right)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(count: usize) -> Vec<(u32, usize)> {
        let mut state = 0x2545_f491_u32;
        (0..count)
            .map(|position| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state % 50, position)
            })
            .collect()
    }

    #[test]
    fn dynamic_sorts_preserve_order_and_stability() {
        let mut items = vec![(2, 'a'), (1, 'b'), (2, 'c'), (1, 'd')];
        sort_by_dyn(&mut items, &mut |x, y| x.0.cmp(&y.0));
        assert_eq!(items, vec![(1, 'b'), (1, 'd'), (2, 'a'), (2, 'c')]);

        let mut nums = vec![5_u32, 1, 4, 2, 3];
        sort_unstable_by_dyn(&mut nums, &mut |x, y| x.cmp(y));
        assert_eq!(nums, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn key_sorts_match_the_standard_sorts() {
        let original = pseudo_random(200);
        let mut expected = original.clone();
        expected.sort_by_key(|item| item.0);
        let mut stable = original.clone();
        sort_by_key_dyn(&mut stable, |item| item.0);
        assert_eq!(stable, expected);
        let mut unstable = original;
        sort_unstable_by_key_dyn(&mut unstable, |item| *item);
        expected.sort();
        assert_eq!(unstable, expected);
    }

    #[test]
    fn empty_and_single_element_inputs_are_unchanged() {
        let mut empty: Vec<u32> = Vec::new();
        sort_by_dyn(&mut empty, &mut |x, y| x.cmp(y));
        sort_unstable_by_dyn(&mut empty, &mut |x, y| x.cmp(y));
        assert!(empty.is_empty());
        let mut one = vec![7_u32];
        sort_by_dyn(&mut one, &mut |x, y| x.cmp(y));
        sort_unstable_by_dyn(&mut one, &mut |x, y| x.cmp(y));
        assert_eq!(one, [7]);
    }

    #[test]
    fn sorted_and_reversed_inputs_sort_ascending() {
        let expected: Vec<u32> = (0..64).collect();
        let mut sorted = expected.clone();
        sort_by_dyn(&mut sorted, &mut |x, y| x.cmp(y));
        assert_eq!(sorted, expected);
        let mut reversed: Vec<u32> = expected.iter().rev().copied().collect();
        sort_by_dyn(&mut reversed, &mut |x, y| x.cmp(y));
        assert_eq!(reversed, expected);
        let mut reversed: Vec<u32> = expected.iter().rev().copied().collect();
        sort_unstable_by_dyn(&mut reversed, &mut |x, y| x.cmp(y));
        assert_eq!(reversed, expected);
    }

    #[test]
    fn stable_sort_keeps_the_order_of_equal_keys() {
        let mut items: Vec<(usize, usize)> =
            (0..40).map(|position| (position % 3, position)).collect();
        sort_by_dyn(&mut items, &mut |x, y| x.0.cmp(&y.0));
        assert!(items.windows(2).all(|pair| match pair {
            [left, right] => left.0 < right.0 || (left.0 == right.0 && left.1 < right.1),
            _ => true,
        }));
    }

    #[test]
    fn random_inputs_match_the_standard_sort() {
        let original = pseudo_random(1000);
        let mut expected = original.clone();
        expected.sort_by_key(|x| x.0);
        let mut stable = original.clone();
        sort_by_dyn(&mut stable, &mut |x, y| x.0.cmp(&y.0));
        assert_eq!(stable, expected);
        let mut unstable = original;
        sort_unstable_by_dyn(&mut unstable, &mut |x, y| x.cmp(y));
        let mut full = expected;
        full.sort();
        assert_eq!(unstable, full);
    }

    #[test]
    fn sort_indices_orders_indices_without_touching_data() {
        let data = [30, 10, 20, 10];
        let stable = sort_indices(data.len(), true, &mut |a, b| data.get(a).cmp(&data.get(b)));
        assert_eq!(stable, [1, 3, 2, 0]);
    }

    #[test]
    fn permutation_helper_rejects_bad_input_without_panicking() {
        let mut data = vec!['a', 'b', 'c'];
        apply_permutation(&mut data, &mut [0, 1]);
        assert_eq!(data, ['a', 'b', 'c']);
        apply_permutation(&mut data, &mut [9, 9, 9]);
        let mut cycle = vec!['a', 'b', 'c'];
        apply_permutation(&mut cycle, &mut [2, 0, 1]);
        assert_eq!(cycle, ['c', 'a', 'b']);
    }
}
