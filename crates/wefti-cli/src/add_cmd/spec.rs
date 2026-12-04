// SPDX-License-Identifier: MIT OR Apache-2.0

use wefti_base::BString;

pub(super) const ADD_HELP: &str =
    "Usage: wefti add <spec> [--name <dep>] [--target <tgt>] [--link <library>]
                 [--private|--public|--interface] [--sha256 <hex>]
                 [--tag <ref>] [--commit <sha>] [--no-lock] [--dry-run]
       wefti add --find <Package> [--components <c1,c2,...>] [--target <tgt>]
                 [--link <library>] [--private|--public|--interface]
                 [--no-lock] [--dry-run]

Use a registry alias, gh:owner/repo[@ref], or an HTTPS archive URL.
Use --dry-run to print the proposed CMakeLists.txt.
";
pub(super) const REMOVE_HELP: &str =
    "Usage: wefti remove <name> [--target <tgt>] [--no-lock] [--dry-run]

Use --dry-run to print the proposed CMakeLists.txt.
";

const FIND_OPTIONS: &[&str] = &[
    "EXACT",
    "QUIET",
    "MODULE",
    "REQUIRED",
    "OPTIONAL",
    "COMPONENTS",
    "OPTIONAL_COMPONENTS",
    "CONFIG",
    "NO_MODULE",
    "GLOBAL",
    "NO_POLICY_SCOPE",
    "BYPASS_PROVIDER",
    "UNWIND_INCLUDE",
    "NAMES",
    "CONFIGS",
    "HINTS",
    "PATHS",
    "REGISTRY_VIEW",
    "PATH_SUFFIXES",
    "NO_DEFAULT_PATH",
    "NO_CMAKE_BUILDS_PATH",
    "NO_PACKAGE_ROOT_PATH",
    "NO_CMAKE_PATH",
    "NO_CMAKE_ENVIRONMENT_PATH",
    "NO_SYSTEM_ENVIRONMENT_PATH",
    "NO_CMAKE_PACKAGE_REGISTRY",
    "NO_CMAKE_SYSTEM_PATH",
    "NO_CMAKE_INSTALL_PREFIX",
    "NO_CMAKE_SYSTEM_PACKAGE_REGISTRY",
    "CMAKE_FIND_ROOT_PATH_BOTH",
    "ONLY_CMAKE_FIND_ROOT_PATH",
    "NO_CMAKE_FIND_ROOT_PATH",
];

#[derive(Default)]
pub(super) struct Options {
    pub(super) target: Option<String>,
    pub(super) no_lock: bool,
    pub(super) dry_run: bool,
}

#[derive(Default)]
pub(super) struct Add {
    pub(super) source: String,
    pub(super) find: bool,
    pub(super) name: Option<String>,
    pub(super) link: Option<String>,
    pub(super) visibility: Option<&'static str>,
    pub(super) components: Vec<String>,
    pub(super) sha256: Option<String>,
    pub(super) tag: Option<String>,
    pub(super) commit: Option<String>,
}

pub(super) enum Action {
    Add(Add),
    Remove(String),
    Help,
}

pub(super) fn parse(args: &[BString], adding: bool) -> Result<(Options, Action), String> {
    let mut args = args.iter().map(|arg| {
        std::str::from_utf8(arg.as_slice()).map_err(|_| "Arguments must be valid UTF-8.".to_owned())
    });
    let mut options = Options::default();
    let mut add = Add::default();
    let mut source = None;
    let mut components = None;
    let mut visibility = None;
    while let Some(arg) = args.next().transpose()? {
        let mut value = || {
            args.next()
                .transpose()?
                .filter(|value| !value.is_empty() && !value.starts_with('-'))
                .map(str::to_owned)
                .ok_or_else(|| format!("Supply a value for {arg}."))
        };
        match arg {
            "-h" | "--help" => return Ok((options, Action::Help)),
            "--target" => set(&mut options.target, value()?, arg)?,
            "--no-lock" => options.no_lock = true,
            "--dry-run" => options.dry_run = true,
            "--find" if adding => {
                set(&mut source, value()?, arg)?;
                add.find = true;
            }
            "--name" if adding => set(&mut add.name, value()?, arg)?,
            "--link" if adding => set(&mut add.link, value()?, arg)?,
            "--tag" if adding => set(&mut add.tag, value()?, arg)?,
            "--commit" if adding => set(&mut add.commit, value()?, arg)?,
            "--sha256" if adding => set(&mut add.sha256, value()?, arg)?,
            "--components" if adding => set(&mut components, value()?, arg)?,
            "--private" | "--public" | "--interface" if adding => set(
                &mut visibility,
                match arg {
                    "--public" => "PUBLIC",
                    "--interface" => "INTERFACE",
                    _ => "PRIVATE",
                },
                "link visibility",
            )?,
            _ if arg.starts_with('-') => return Err(format!("Unknown option {arg:?}.")),
            _ => set(&mut source, arg.to_owned(), "dependency")?,
        }
    }
    if let Some(target) = &options.target {
        validate_identifier(target, "project target", false)?;
    }
    let source = source.ok_or("Supply a dependency. Run with --help for usage.")?;
    if !adding {
        validate_identifier(&source, "dependency name", false)?;
        return Ok((options, Action::Remove(source)));
    }
    if add.find {
        validate_identifier(&source, "package name", false)?;
        if [&add.name, &add.commit, &add.tag, &add.sha256]
            .into_iter()
            .any(Option::is_some)
        {
            return Err("Use --name, --commit, --tag, and --sha256 with a fetch source.".into());
        }
    } else if components.is_some() {
        return Err("Use --components with --find.".into());
    }
    if let Some(components) = components {
        for component in components.split(',') {
            validate_identifier(component, "package component", false)?;
            if FIND_OPTIONS.contains(&component.to_ascii_uppercase().as_str()) {
                return Err(format!(
                    "CMake reserves {component:?} as a find_package option. Supply a component name."
                ));
            }
            add.components.push(component.to_owned());
        }
    }
    if let Some(name) = &add.name {
        validate_identifier(name, "dependency name", false)?;
    }
    if let Some(link) = &add.link {
        validate_identifier(link, "link library", true)?;
        if matches!(
            link.as_str(),
            "debug"
                | "optimized"
                | "general"
                | "PRIVATE"
                | "PUBLIC"
                | "INTERFACE"
                | "LINK_PRIVATE"
                | "LINK_PUBLIC"
                | "LINK_INTERFACE_LIBRARIES"
        ) {
            return Err("Supply a library name for --link. CMake reserves this keyword.".into());
        }
    }
    add.source = source;
    add.visibility = visibility;
    Ok((options, Action::Add(add)))
}

fn set<T>(slot: &mut Option<T>, value: T, label: &str) -> Result<(), String> {
    if slot.replace(value).is_some() {
        return Err(format!("Supply {label} only once."));
    }
    Ok(())
}

pub(super) fn validate_identifier(
    value: &str,
    label: &str,
    namespaced: bool,
) -> Result<(), String> {
    let valid_segment = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
    };
    let valid = if namespaced {
        value.split("::").all(valid_segment)
    } else {
        valid_segment(value)
    };
    if !valid || value.len() > 256 {
        return Err(format!(
            "Invalid {label} {value:?}. Supply a literal CMake name."
        ));
    }
    Ok(())
}
