// SPDX-License-Identifier: MIT OR Apache-2.0

//! Code-size-friendly sorting helpers that avoid per-closure monomorphization bloat.
//!
//! `slice::sort_by` monomorphizes Rust's full driftsort implementation for every
//! distinct closure type, adding over 1 MiB of duplicated machine code across the
//! workspace. Routing cold sorts through a trait-object comparator limits codegen
//! to at most one instantiation per element type `T`.

use std::cmp::Ordering;

/// Stable sort using a dynamically dispatched comparator to avoid closure monomorphization.
#[inline(never)]
pub fn sort_by_dyn<T>(slice: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    slice.sort_by(|a, b| cmp(a, b));
}

/// Unstable sort using a dynamically dispatched comparator to avoid closure monomorphization.
#[inline(never)]
pub fn sort_unstable_by_dyn<T>(slice: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    slice.sort_unstable_by(|a, b| cmp(a, b));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_sorts_preserve_order_and_stability() {
        let mut items = vec![(2, 'a'), (1, 'b'), (2, 'c'), (1, 'd')];
        sort_by_dyn(&mut items, &mut |x, y| x.0.cmp(&y.0));
        assert_eq!(items, vec![(1, 'b'), (1, 'd'), (2, 'a'), (2, 'c')]);

        let mut nums = vec![5_u32, 1, 4, 2, 3];
        sort_unstable_by_dyn(&mut nums, &mut |x, y| x.cmp(y));
        assert_eq!(nums, vec![1, 2, 3, 4, 5]);
    }
}
