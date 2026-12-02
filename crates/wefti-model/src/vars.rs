// SPDX-License-Identifier: MIT OR Apache-2.0

//! Scoped variables shared between evaluation and the directory model.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use wefti_base::{BString, hash::Sha256Hasher};

const SHARDS: usize = 64;

type Bindings = BTreeMap<BString, Binding>;

/// One shard of a [`VarLayer`], with a lazily cached digest of its set bindings.
///
/// Cloning clears the cached digest, so copy-on-write mutation via `Arc::make_mut`
/// invalidates only the affected shard. Untouched shards share their digest across
/// directories.
#[derive(Debug, Default)]
struct Shard {
    bindings: Bindings,
    visible: OnceLock<Option<[u8; 32]>>,
}

impl Clone for Shard {
    fn clone(&self) -> Self {
        Self {
            bindings: self.bindings.clone(),
            visible: OnceLock::new(),
        }
    }
}

impl Shard {
    /// The digest of the set bindings of the shard, as the only layer that binds
    /// names of this shard shows them. `None` if no binding is set.
    fn visible_digest(&self) -> Option<[u8; 32]> {
        *self.visible.get_or_init(|| {
            set_digest(
                self.bindings
                    .iter()
                    .filter_map(|(name, binding)| match binding {
                        Binding::Set(value) => Some((name, value)),
                        Binding::Unset => None,
                    }),
            )
        })
    }
}

/// Hash `(name, value)` pairs in name order. `None` if there are no pairs.
fn set_digest<'a>(pairs: impl Iterator<Item = (&'a BString, &'a BString)>) -> Option<[u8; 32]> {
    let mut hasher = Sha256Hasher::new();
    let mut count = 0_u64;
    for (name, value) in pairs {
        count = count.saturating_add(1);
        hasher.update(&(name.len() as u64).to_le_bytes());
        hasher.update(name);
        hasher.update(&(value.len() as u64).to_le_bytes());
        hasher.update(value);
    }
    hasher.update(&count.to_le_bytes());
    (count > 0).then(|| hasher.finalize_bytes())
}

/// A value or an unset marker in one variable scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Binding {
    /// The variable has this value.
    Set(BString),
    /// The variable is undefined and hides any outer binding.
    Unset,
}

/// One variable scope. A write copies only the affected shared shard.
#[derive(Clone, Debug)]
pub struct VarLayer {
    shards: [Option<Arc<Shard>>; SHARDS],
}

impl Default for VarLayer {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| None),
        }
    }
}

impl VarLayer {
    /// Get the shard index for a variable name.
    #[must_use]
    pub fn shard_index(name: &[u8]) -> usize {
        let hash = name.iter().fold(2_166_136_261_u32, |hash, &byte| {
            (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
        });
        (hash as usize) % SHARDS
    }

    /// Look up a binding with an index from `shard_index`.
    #[must_use]
    pub fn get_at(&self, name: &[u8], shard: usize) -> Option<&Binding> {
        self.shards.get(shard)?.as_ref()?.bindings.get(name)
    }

    /// Insert or replace a binding.
    pub fn set(&mut self, name: &[u8], binding: Binding) -> Option<Binding> {
        let index = Self::shard_index(name);
        let shard = self.shards.get_mut(index)?;
        let entry = Arc::make_mut(shard.get_or_insert_with(Arc::default));
        // Clear any previously computed digest on an unshared shard before mutating.
        let _ = entry.visible.take();
        if let Some(previous) = entry.bindings.get_mut(name) {
            Some(std::mem::replace(previous, binding))
        } else {
            entry.bindings.insert(name.into(), binding)
        }
    }

    /// Iterate over this scope's bindings.
    pub fn iter(&self) -> impl Iterator<Item = (&BString, &Binding)> {
        self.shards
            .iter()
            .flatten()
            .flat_map(|shard| shard.bindings.iter())
    }

    /// Take the bindings from this scope.
    pub fn into_bindings(self) -> impl Iterator<Item = (BString, Binding)> {
        self.shards
            .into_iter()
            .flatten()
            .flat_map(|shard| Arc::unwrap_or_clone(shard).bindings)
    }
}

impl Extend<(BString, Binding)> for VarLayer {
    fn extend<T: IntoIterator<Item = (BString, Binding)>>(&mut self, iter: T) {
        for (name, binding) in iter {
            self.set(&name, binding);
        }
    }
}

/// A frozen view of the normal variables visible when a directory ends.
#[derive(Clone, Debug, Default)]
pub struct VarSnapshot {
    layers: Arc<[VarLayer]>,
}

impl VarSnapshot {
    /// Capture scope layers in order from the outermost to the innermost.
    #[must_use]
    pub fn from_layers(layers: impl IntoIterator<Item = VarLayer>) -> Self {
        Self {
            layers: layers.into_iter().collect(),
        }
    }

    /// Get the visible value for a name.
    #[must_use]
    pub fn get(&self, name: &[u8]) -> Option<&BString> {
        let shard = VarLayer::shard_index(name);
        match self
            .layers
            .iter()
            .rev()
            .find_map(|layer| layer.get_at(name, shard))
        {
            Some(Binding::Set(value)) => Some(value),
            _ => None,
        }
    }

    /// Return whether this view has a value for the name.
    #[must_use]
    pub fn contains_key(&self, name: &[u8]) -> bool {
        self.get(name).is_some()
    }

    /// Insert a value into the innermost layer of this view.
    pub fn insert(&mut self, name: BString, value: BString) -> Option<BString> {
        let old = self.get(&name).cloned();
        if self.layers.is_empty() {
            self.layers = Arc::from([VarLayer::default()]);
        }
        if let Some(top) = Arc::make_mut(&mut self.layers).last_mut() {
            top.set(&name, Binding::Set(value));
        }
        old
    }

    /// Remove the visible value for a name.
    pub fn remove(&mut self, name: &[u8]) -> Option<BString> {
        let old = self.get(name)?.clone();
        if let Some(top) = Arc::make_mut(&mut self.layers).last_mut() {
            top.set(name, Binding::Unset);
        }
        Some(old)
    }

    /// Iterate over the visible variables in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&BString, &BString)> {
        let mut visible = BTreeMap::new();
        for layer in self.layers.iter().rev() {
            for (name, binding) in layer.iter() {
                visible.entry(name).or_insert(binding);
            }
        }
        visible
            .into_iter()
            .filter_map(|(name, binding)| match binding {
                Binding::Set(value) => Some((name, value)),
                Binding::Unset => None,
            })
    }

    /// Iterate over the names of the visible variables.
    pub fn keys(&self) -> impl Iterator<Item = &BString> {
        self.iter().map(|(name, _)| name)
    }

    /// Count the visible variables.
    #[must_use]
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// Digest of the visible variables.
    ///
    /// The digest depends only on the visible `(name, value)` map, not on the layers
    /// or the order of the bindings. Example: one layer with `A=1` and two layers with
    /// `A=0` and then `A=1` give the same digest.
    ///
    /// Names in different shards are disjoint, so the digest hashes each shard on its
    /// own. A shard that only one layer binds uses its cached digest. Only a shard
    /// that two or more layers bind needs a merge.
    #[must_use]
    pub fn visible_digest(&self) -> [u8; 32] {
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"wefti-visible-vars.v1");
        for index in 0..SHARDS {
            let mut bound = self
                .layers
                .iter()
                .filter_map(|layer| layer.shards.get(index).and_then(Option::as_deref));
            let digest = match (bound.next(), bound.next()) {
                (None, _) => None,
                (Some(only), None) => only.visible_digest(),
                (Some(_), Some(_)) => self.merged_shard_digest(index),
            };
            if let Some(digest) = digest {
                hasher.update(&(index as u64).to_le_bytes());
                hasher.update(&digest);
            }
        }
        hasher.finalize_bytes()
    }

    /// Digest of the visible bindings of shard `index` across all layers.
    fn merged_shard_digest(&self, index: usize) -> Option<[u8; 32]> {
        let mut visible: BTreeMap<&BString, &Binding> = BTreeMap::new();
        for layer in self.layers.iter().rev() {
            if let Some(shard) = layer.shards.get(index).and_then(Option::as_deref) {
                for (name, binding) in &shard.bindings {
                    visible.entry(name).or_insert(binding);
                }
            }
        }
        set_digest(
            visible
                .into_iter()
                .filter_map(|(name, binding)| match binding {
                    Binding::Set(value) => Some((name, value)),
                    Binding::Unset => None,
                }),
        )
    }

    /// Return whether the view contains no visible variables.
    ///
    /// Scan the layers from the innermost to the outermost without allocation. A set
    /// binding makes the view nonempty if it is the visible binding for its name. An
    /// inner unset binding can hide every outer binding, so the scan can visit each
    /// binding once.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.layers.iter().rev().any(|layer| {
            layer.iter().any(|(name, binding)| {
                matches!(binding, Binding::Set(_)) && self.get(name).is_some()
            })
        })
    }
}

impl Extend<(BString, BString)> for VarSnapshot {
    fn extend<T: IntoIterator<Item = (BString, BString)>>(&mut self, iter: T) {
        for (name, value) in iter {
            self.insert(name, value);
        }
    }
}

impl PartialEq for VarSnapshot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.layers, &other.layers) || self.iter().eq(other.iter())
    }
}

impl Eq for VarSnapshot {}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(bindings: &[(&str, Option<&str>)]) -> VarLayer {
        let mut layer = VarLayer::default();
        for &(name, value) in bindings {
            let binding = value.map_or(Binding::Unset, |value| Binding::Set(value.into()));
            layer.set(name.as_bytes(), binding);
        }
        layer
    }

    #[test]
    fn is_empty_matches_the_visible_bindings() {
        assert!(VarSnapshot::default().is_empty());
        assert!(VarSnapshot::from_layers([VarLayer::default(), VarLayer::default()]).is_empty());

        let hidden = VarSnapshot::from_layers([layer(&[("a", Some("1"))]), layer(&[("a", None)])]);
        assert!(hidden.is_empty());
        assert_eq!(hidden.len(), 0);

        let mixed = VarSnapshot::from_layers([
            layer(&[("a", Some("1")), ("b", Some("2"))]),
            layer(&[("a", None)]),
        ]);
        assert!(!mixed.is_empty());
        assert_eq!(mixed.len(), 1);
    }

    #[test]
    fn snapshot_keeps_previous_bindings_after_scope_writes() {
        let mut outer = VarLayer::default();
        outer.set(b"A", Binding::Set("original".into()));
        outer.set(b"B", Binding::Set("hidden".into()));
        let mut inner = VarLayer::default();
        inner.set(b"B", Binding::Unset);
        inner.set(b"C", Binding::Set("inner".into()));
        let earlier = VarSnapshot::from_layers([outer.clone(), inner.clone()]);

        outer.set(b"A", Binding::Set("new".into()));
        inner.set(b"B", Binding::Set("visible".into()));
        let later = VarSnapshot::from_layers([outer, inner]);
        assert_eq!(earlier.get(b"A"), Some(&BString::from("original")));
        assert_eq!(earlier.get(b"B"), None);
        assert_eq!(later.get(b"A"), Some(&BString::from("new")));
        assert_eq!(later.get(b"B"), Some(&BString::from("visible")));
        assert_eq!(
            earlier
                .keys()
                .map(|name| name.as_slice())
                .collect::<Vec<_>>(),
            [b"A".as_slice(), b"C"]
        );
        assert_eq!(
            later.keys().map(|name| name.as_slice()).collect::<Vec<_>>(),
            [b"A".as_slice(), b"B", b"C"]
        );
    }

    #[test]
    fn visible_digest_tracks_values_not_layers() {
        let mut outer = VarLayer::default();
        outer.set(b"ALPHA", Binding::Set("1".into()));
        outer.set(b"BETA", Binding::Set("2".into()));
        let base = VarSnapshot::from_layers([outer.clone()]);
        let same = VarSnapshot::from_layers([outer.clone()]);
        assert_eq!(base.visible_digest(), same.visible_digest());

        // The same visible map from other layers and other shadowed bindings.
        let mut low = VarLayer::default();
        low.set(b"ALPHA", Binding::Set("old".into()));
        low.set(b"GAMMA", Binding::Set("hidden".into()));
        let mut high = VarLayer::default();
        high.set(b"ALPHA", Binding::Set("1".into()));
        high.set(b"BETA", Binding::Set("2".into()));
        high.set(b"GAMMA", Binding::Unset);
        high.set(b"DELTA", Binding::Unset);
        let layered = VarSnapshot::from_layers([low, high, VarLayer::default()]);
        assert_eq!(base.visible_digest(), layered.visible_digest());

        let mut edited = outer.clone();
        edited.set(b"ALPHA", Binding::Set("changed".into()));
        let modified = VarSnapshot::from_layers([edited]);
        assert_ne!(base.visible_digest(), modified.visible_digest());

        let mut unset = outer;
        unset.set(b"BETA", Binding::Unset);
        let removed = VarSnapshot::from_layers([unset]);
        assert_ne!(base.visible_digest(), removed.visible_digest());
        assert_ne!(modified.visible_digest(), removed.visible_digest());

        let empty = VarSnapshot::default();
        let mut only_unset = VarLayer::default();
        only_unset.set(b"ALPHA", Binding::Unset);
        assert_eq!(
            empty.visible_digest(),
            VarSnapshot::from_layers([only_unset]).visible_digest()
        );
    }
}
