// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::OnceLock;

use wefti_json::{FieldError, FromJson, ReadOptions, Value, object, parse, req};

const PACKAGES: &str = include_str!("../../../wefti-data/data/packages.json");
static REGISTRY: OnceLock<Result<Vec<Package>, String>> = OnceLock::new();

pub(super) struct Package {
    name: String,
    aliases: Vec<String>,
    pub(super) cmake_name: String,
    pub(super) repository: String,
    pub(super) default_tag: String,
    pub(super) link_target: String,
}

impl FromJson for Package {
    fn from_json(value: &Value) -> Result<Self, FieldError> {
        let value = object(value)?;
        Ok(Self {
            name: req(value, "name")?,
            aliases: req(value, "aliases")?,
            cmake_name: req(value, "cmake_name")?,
            repository: req(value, "repository")?,
            default_tag: req(value, "default_tag")?,
            link_target: req(value, "link_target")?,
        })
    }
}

pub(super) fn lookup(alias: &str) -> Result<Option<&'static Package>, String> {
    let packages = REGISTRY
        .get_or_init(|| {
            let value = parse(PACKAGES.as_bytes(), &ReadOptions::default())
                .map_err(|error| format!("Cannot parse the package registry. {}", error.message))?;
            object(&value)
                .and_then(|root| req(root, "packages"))
                .map_err(|error| format!("Cannot read the package registry. {error}"))
        })
        .as_ref()
        .map_err(Clone::clone)?;
    Ok(packages.iter().find(|entry| {
        entry.name.eq_ignore_ascii_case(alias)
            || entry.cmake_name.eq_ignore_ascii_case(alias)
            || entry
                .aliases
                .iter()
                .any(|name| name.eq_ignore_ascii_case(alias))
    }))
}
