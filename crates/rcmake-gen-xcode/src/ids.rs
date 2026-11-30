//! Stable Xcode object IDs and cache entries.

use std::fmt::Write as _;

use rcmake_model::{Cache, CacheEntry, CacheType};

use sha2::{Digest, Sha256};

use crate::object::Isa;

pub(crate) fn generate(isa: Isa, key: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((isa as u32).to_le_bytes());
    hash.update(key.as_bytes());
    let mut id = String::with_capacity(24);
    for byte in hash.finalize().iter().take(12) {
        let _ = write!(id, "{byte:02X}");
    }
    id
}

/// Return the stored object ID of the cache entry `key`.
///
/// `cmGlobalXCodeGenerator::GetOrCreateId` uses a stored value as it is. A
/// project can set the entry itself, for example to a UUID such as
/// `8d538cbe-01bf-4a2e-a98a-6c368fdf13d7`.
pub(crate) fn cached<'a>(cache: &'a Cache, key: &str) -> Option<&'a str> {
    std::str::from_utf8(cache.get(key.as_bytes())?.value.as_slice()).ok()
}

/// Store a generated object ID in the cache entry `name` if the entry does not
/// exist, as `cmGlobalXCodeGenerator::GetOrCreateId` does.
pub(crate) fn store(cache: &mut Cache, name: String, isa: Isa, key: &str) {
    if cache.get(name.as_bytes()).is_none() {
        cache.insert(
            name.into(),
            CacheEntry {
                value: generate(isa, key).into(),
                ty: CacheType::Internal,
                help: "Stored Xcode object GUID".into(),
                advanced: false,
                props: Default::default(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_any_stored_object_id() {
        let mut cache = Cache::default();
        let uuid = "8d538cbe-01bf-4a2e-a98a-6c368fdf13d7";
        cache.insert(
            "lib_GUID_CMAKE".into(),
            CacheEntry {
                value: uuid.into(),
                ty: CacheType::Internal,
                help: "Project GUID".into(),
                advanced: false,
                props: Default::default(),
            },
        );
        store(
            &mut cache,
            "lib_GUID_CMAKE".into(),
            Isa::PBXNativeTarget,
            "PBXNativeTarget:lib:lib",
        );
        store(
            &mut cache,
            "app_GUID_CMAKE".into(),
            Isa::PBXNativeTarget,
            "PBXNativeTarget:app:app",
        );
        assert_eq!(cached(&cache, "lib_GUID_CMAKE"), Some(uuid));
        let stored = cache
            .get(b"lib_GUID_CMAKE".as_slice())
            .map(|entry| &entry.help);
        assert_eq!(
            stored.map(|help| help.as_slice()),
            Some(b"Project GUID".as_slice())
        );
        assert_eq!(
            cached(&cache, "app_GUID_CMAKE"),
            Some(generate(Isa::PBXNativeTarget, "PBXNativeTarget:app:app").as_str())
        );
    }

    #[test]
    fn hashes_the_little_endian_type_and_the_role() {
        let id = generate(Isa::PBXNativeTarget, "target/app");
        assert_eq!(id, "C32980B9E35378C7F8F1F755");
        assert_ne!(id, generate(Isa::PBXAggregateTarget, "target/app"));
        assert_ne!(id, generate(Isa::PBXNativeTarget, "target/other"));
    }
}
