use rcmake_diag::{Backtrace, FrameKind, PolicyId, PolicyMap, PolicyStatus};
use rcmake_genex::{ArtifactKind, ArtifactPart, ConfigId, GenexHost, evaluate};
use rcmake_model::{GeneratorKind, ImportedVisibility, LinkItem, TargetKind, TargetOrigin};

use super::*;

fn model(system: &str) -> ProjectModel {
    let mut model = ProjectModel::default();
    model.set_root_dirs("/src".into(), "/build".into());
    model
        .global
        .props
        .set("CMAKE_SYSTEM_NAME".into(), system.into());
    model
}

fn add(model: &mut ProjectModel, name: &str, kind: TargetKind) -> TargetId {
    add_in(model, name, kind, TargetOrigin::Normal, DirId::ROOT)
}

fn add_in(
    model: &mut ProjectModel,
    name: &str,
    kind: TargetKind,
    origin: TargetOrigin,
    dir: DirId,
) -> TargetId {
    model
        .add_target(Target::new(
            name.into(),
            kind,
            origin,
            dir,
            Backtrace::default(),
            PolicyMap::default(),
        ))
        .unwrap()
}

fn usage(model: &mut ProjectModel, id: TargetId, field: UsageField, value: &str) {
    model
        .target_mut(id)
        .unwrap()
        .usage
        .push(field, BT::new(value.into(), Backtrace::default()));
}

fn prop(model: &mut ProjectModel, id: TargetId, key: &str, value: &str) {
    model
        .target_mut(id)
        .unwrap()
        .props
        .set(key.into(), value.into());
}

fn link(model: &mut ProjectModel, id: TargetId, interface: bool, items: &[&str]) {
    let dir = model.target(id).unwrap().dir;
    let usage = &mut model.target_mut(id).unwrap().usage;
    let entries = if interface {
        &mut usage.interface_link_libraries
    } else {
        &mut usage.link_libraries
    };
    entries
        .get_or_insert_default()
        .extend(items.iter().map(|name| LinkItem {
            opens_lookup_scope: false,
            closes_lookup_scope: false,
            scope: None,
            text: BT::new((*name).into(), Backtrace::default()),
            lookup_dir: dir,
        }));
}

fn eval(
    resolver: &mut UsageResolver<'_>,
    expression: &[u8],
    ctx: &EvalContext,
) -> Result<BString, GenexError> {
    evaluate(
        &rcmake_genex::parse(expression)?,
        ctx,
        &mut resolver.host(DirId::ROOT),
    )
    .map(|result| result.0)
}

fn values(entries: &[BT<BString>]) -> BString {
    list::join(entries.iter().map(|entry| &entry.value))
}

fn link_line(items: &[ResolvedLinkItem]) -> BString {
    list::join(items.iter().map(|entry| &entry.text.value))
}

#[test]
fn cmp0099_new_collects_cyclic_static_link_depends_in_first_visit_order() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    model
        .target_mut(app)
        .unwrap()
        .policies
        .policies
        .set(PolicyId::new(99), PolicyStatus::New)
        .unwrap();
    let libraries: Vec<_> = (0..16).map(|index| format!("lib{index}")).collect();
    link(&mut model, app, false, &[&libraries[0]]);
    for name in &libraries {
        let library = add(&mut model, name, TargetKind::StaticLibrary);
        usage(&mut model, library, UsageField::InterfaceLinkDepends, name);
        let dependencies: Vec<_> = libraries
            .iter()
            .filter(|dependency| *dependency != name)
            .map(|dependency| format!("$<LINK_ONLY:{dependency}>"))
            .collect();
        let dependencies: Vec<_> = dependencies.iter().map(String::as_str).collect();
        link(&mut model, library, true, &dependencies);
    }

    let traversal = link_property_traversal(model.target(app).unwrap());
    let mut resolver = UsageResolver::new(&model);
    let result = resolver
        .collect_property_with(
            app,
            b"LINK_DEPENDS",
            &EvalContext::default(),
            Some(traversal),
        )
        .unwrap();
    assert_eq!(values(&result.entries), libraries.join(";"));
}

#[test]
fn deep_500_target_link_chain_resolves_without_depth_error() {
    let mut model = model("Linux");
    let mut apps = Vec::new();
    for idx in 0..500 {
        let name = format!("lib{idx}");
        let cur = add(&mut model, &name, TargetKind::StaticLibrary);
        usage(
            &mut model,
            cur,
            UsageField::InterfaceLinkDepends,
            &format!("dep{idx}"),
        );
        if idx > 0 {
            let prev_name = format!("lib{}", idx - 1);
            let half_name = format!("$<LINK_ONLY:lib{}>", idx / 2);
            link(&mut model, cur, true, &[&prev_name, &half_name]);
        }
        if idx % 10 == 9 {
            let app = add(&mut model, &format!("app{idx}"), TargetKind::Executable);
            link(&mut model, app, false, &[&name]);
            apps.push((app, idx + 1));
        }
    }

    let mut resolver = UsageResolver::new(&model);
    for (app, expected) in apps {
        let traversal = link_property_traversal(model.target(app).unwrap());
        let result = resolver
            .collect_property_with(
                app,
                b"LINK_DEPENDS",
                &EvalContext::default(),
                Some(traversal),
            )
            .unwrap();
        assert_eq!(result.entries.len(), expected);
    }
}

fn command_entry(value: &str, command: &str, line: u32) -> BT<BString> {
    BT::new(
        value.into(),
        Backtrace::default().push(Frame {
            file: b"/src/CMakeLists.txt".as_slice().into(),
            line,
            name: Some(command.as_bytes().into()),
            kind: FrameKind::Command,
        }),
    )
}

#[test]
fn compile_definitions_use_current_values_from_the_targets_directory() {
    use UsageField::CompileDefinitions;

    let mut model = model("Linux");
    let early = add(&mut model, "early", TargetKind::StaticLibrary);
    let root = DirId::ROOT;
    let before = command_entry("BEFORE", "add_definitions", 2);
    let removed = command_entry("REMOVED", "add_compile_definitions", 3);
    let app = add(&mut model, "app", TargetKind::StaticLibrary);
    let target = &mut model.target_mut(app).unwrap().usage;
    for entry in [
        before.clone(),
        removed,
        command_entry("OWN", "target_compile_definitions", 5),
    ] {
        target.push(CompileDefinitions, entry);
    }
    model.dir_mut(root).usage.push(CompileDefinitions, before);
    model.dir_mut(root).usage.push(
        CompileDefinitions,
        command_entry("AFTER", "add_definitions", 7),
    );
    let child = model
        .add_directory(
            root,
            "/src/child".into(),
            "/build/child".into(),
            Backtrace::default(),
        )
        .unwrap();
    let child_app = add_in(
        &mut model,
        "child",
        TargetKind::StaticLibrary,
        TargetOrigin::Normal,
        child,
    );
    model.dir_mut(root).usage.push(
        CompileDefinitions,
        command_entry("PARENT_AFTER", "add_compile_definitions", 9),
    );
    let imported = add_in(
        &mut model,
        "imported",
        TargetKind::StaticLibrary,
        TargetOrigin::Imported(ImportedVisibility::Global),
        root,
    );
    let interface = add(&mut model, "interface", TargetKind::InterfaceLibrary);
    let mut resolver = UsageResolver::new(&model);
    for (id, expected) in [
        (early, "BEFORE;AFTER;PARENT_AFTER"),
        (app, "OWN;BEFORE;AFTER;PARENT_AFTER"),
        (child_app, "BEFORE;AFTER"),
        (imported, ""),
        (interface, ""),
    ] {
        let result = resolver
            .collect_property(
                id,
                CompileDefinitions.name().as_bytes(),
                &EvalContext::default(),
            )
            .unwrap();
        assert_eq!(values(&result.entries), expected);
    }
}

#[test]
fn directory_includes_keep_target_search_order_and_options_keep_their_snapshot() {
    use UsageField::*;

    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::StaticLibrary);
    let early = add(&mut model, "early", TargetKind::StaticLibrary);
    let override_target = add(&mut model, "override_target", TargetKind::StaticLibrary);
    let directory = &mut model.dir_mut(DirId::ROOT).usage;
    directory.push(
        IncludeDirectories,
        command_entry("/before", "include_directories", 2),
    );
    directory.push(
        IncludeDirectories,
        command_entry("/initial", "include_directories", 1),
    );
    directory.push(
        IncludeDirectories,
        command_entry("/after", "include_directories", 6),
    );
    let initial_includes = directory.entries(IncludeDirectories).to_vec();
    for (field, first, last) in [
        (CompileOptions, "-fno-common", "-fno-omit-frame-pointer"),
        (LinkOptions, "-L/initial", "-L/after"),
        (LinkDirectories, "/initial-lib", "/after-lib"),
    ] {
        directory.push(field, BT::new(first.into(), Backtrace::default()));
        directory.push(field, BT::new(last.into(), Backtrace::default()));
    }
    for entry in initial_includes {
        model
            .target_mut(app)
            .unwrap()
            .usage
            .push(IncludeDirectories, entry);
    }
    model
        .target_mut(app)
        .unwrap()
        .usage
        .fields
        .get_mut(&IncludeDirectories)
        .unwrap()
        .insert(2, command_entry("/own", "target_include_directories", 4));
    usage(&mut model, override_target, IncludeDirectories, "/override");
    for (field, first) in [
        (CompileOptions, "-fno-common"),
        (LinkOptions, "-L/initial"),
        (LinkDirectories, "/initial-lib"),
    ] {
        usage(&mut model, app, field, first);
    }
    let mut resolver = UsageResolver::new(&model);
    let ctx = EvalContext::default();
    for (id, field, expected) in [
        (app, IncludeDirectories, "/before;/initial;/own;/after"),
        (override_target, IncludeDirectories, "/override"),
        (app, CompileOptions, "-fno-common"),
        (app, LinkOptions, "-L/initial"),
        (app, LinkDirectories, "/initial-lib"),
        (early, CompileOptions, ""),
        (early, LinkOptions, ""),
        (early, LinkDirectories, ""),
    ] {
        let result = resolver
            .collect_property(id, field.name().as_bytes(), &ctx)
            .unwrap();
        assert_eq!(values(&result.entries), expected);
    }
}

#[test]
fn diamond_matches_compile_property_and_link_line_order() {
    let mut model = model("Linux");
    let top = add(&mut model, "top", TargetKind::StaticLibrary);
    let left = add(&mut model, "left", TargetKind::StaticLibrary);
    let right = add(&mut model, "right", TargetKind::StaticLibrary);
    let base = add(&mut model, "base", TargetKind::StaticLibrary);
    let ctx = EvalContext::default();
    for (id, name) in [
        (top, "top"),
        (left, "left"),
        (right, "right"),
        (base, "base"),
    ] {
        usage(
            &mut model,
            id,
            UsageField::InterfaceCompileDefinitions,
            name,
        );
    }
    usage(&mut model, top, UsageField::CompileDefinitions, "top");
    link(&mut model, top, false, &["left", "right"]);
    link(&mut model, top, true, &["left", "right"]);
    link(&mut model, left, true, &["base"]);
    link(&mut model, right, true, &["base"]);

    let mut resolver = UsageResolver::new(&model);
    assert_eq!(
        values(
            &resolver
                .collect(top, UsageField::CompileDefinitions, &ctx)
                .unwrap()
                .entries
        ),
        "top;left;base;right"
    );
    assert_eq!(
        eval(
            &mut resolver,
            b"$<TARGET_PROPERTY:top,INTERFACE_LINK_LIBRARIES>",
            &ctx
        )
        .unwrap(),
        "left;right;base;base"
    );
    assert_eq!(
        link_line(&resolver.collect_link_items(top, &ctx).unwrap()),
        "left;right;base"
    );
    assert!(resolver.memo.keys().all(|key| key.head.is_none()));
}

#[test]
fn link_only_skips_compile_usage_and_keeps_link_usage() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    let mid = add(&mut model, "mid", TargetKind::StaticLibrary);
    let hidden = add(&mut model, "hidden", TargetKind::StaticLibrary);
    usage(
        &mut model,
        hidden,
        UsageField::InterfaceCompileDefinitions,
        "HIDDEN",
    );
    usage(
        &mut model,
        hidden,
        UsageField::InterfaceIncludeDirectories,
        "/hidden",
    );
    usage(
        &mut model,
        hidden,
        UsageField::InterfaceLinkOptions,
        "-pthread",
    );
    link(&mut model, app, false, &["mid"]);
    link(
        &mut model,
        mid,
        true,
        &["$<LINK_ONLY:$<TARGET_NAME_IF_EXISTS:hidden>>"],
    );
    model
        .target_mut(app)
        .unwrap()
        .policies
        .policies
        .set(PolicyId::new(99), PolicyStatus::New)
        .unwrap();
    let ctx = EvalContext::default();
    let mut resolver = UsageResolver::new(&model);

    assert!(resolver.collect_includes(app, &ctx).unwrap().is_empty());
    assert!(
        resolver
            .collect(app, UsageField::CompileDefinitions, &ctx)
            .unwrap()
            .entries
            .is_empty()
    );
    assert_eq!(
        values(
            &resolver
                .collect(app, UsageField::LinkOptions, &ctx)
                .unwrap()
                .entries
        ),
        "-pthread"
    );
    assert_eq!(
        link_line(&resolver.collect_link_items(app, &ctx).unwrap()),
        "mid;hidden"
    );
}

#[test]
fn two_pass_evaluation_and_head_sensitive_memoization() {
    let mut model = model("Linux");
    let a = add(&mut model, "a", TargetKind::Executable);
    let b = add(&mut model, "b", TargetKind::Executable);
    let interface = add(&mut model, "api", TargetKind::InterfaceLibrary);
    for (id, name) in [(a, "FIRST"), (b, "SECOND")] {
        prop(&mut model, id, "KEY", name);
        prop(&mut model, id, "EXPR", "$<TARGET_PROPERTY:KEY>");
        link(&mut model, id, false, &["api"]);
    }
    usage(
        &mut model,
        interface,
        UsageField::InterfaceCompileDefinitions,
        "$<TARGET_PROPERTY:KEY>",
    );
    let mut resolver = UsageResolver::new(&model);
    let ctx = EvalContext {
        head: Some(handle(a)),
        ..Default::default()
    };
    assert_eq!(
        eval(
            &mut resolver,
            b"$<TARGET_GENEX_EVAL:b,$<TARGET_PROPERTY:EXPR>>",
            &ctx
        )
        .unwrap(),
        "SECOND"
    );
    for (id, value) in [(a, "FIRST"), (b, "SECOND"), (a, "FIRST")] {
        let result = resolver
            .collect(id, UsageField::CompileDefinitions, &EvalContext::default())
            .unwrap();
        assert_eq!(values(&result.entries), value);
        assert!(result.flags.head_sensitive);
    }
    let heads: HashSet<_> = resolver
        .memo
        .keys()
        .filter(|key| key.target == interface)
        .map(|key| key.head)
        .collect();
    assert_eq!(heads, HashSet::from([Some(a), Some(b)]));
}

#[test]
fn active_property_cycle_is_distinct_from_a_static_link_cycle() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    let one = add(&mut model, "one", TargetKind::StaticLibrary);
    let two = add(&mut model, "two", TargetKind::StaticLibrary);
    link(&mut model, app, false, &["one"]);
    link(&mut model, one, true, &["two"]);
    link(&mut model, two, true, &["one"]);
    usage(
        &mut model,
        one,
        UsageField::InterfaceCompileDefinitions,
        "ONE",
    );
    usage(
        &mut model,
        two,
        UsageField::InterfaceCompileDefinitions,
        "TWO",
    );
    prop(&mut model, two, "LINK_INTERFACE_MULTIPLICITY", "3");
    let ctx = EvalContext::default();
    assert_eq!(
        values(
            &collect(&model, app, UsageField::CompileDefinitions, &ctx)
                .unwrap()
                .entries
        ),
        "ONE;TWO"
    );
    assert_eq!(
        link_line(&collect_link_items(&model, app, &ctx).unwrap()),
        "one;two;one;two;one;two"
    );

    usage(
        &mut model,
        two,
        UsageField::InterfaceCompileDefinitions,
        "$<TARGET_PROPERTY:app,COMPILE_DEFINITIONS>",
    );
    assert_eq!(
        values(
            &collect(&model, app, UsageField::CompileDefinitions, &ctx)
                .unwrap()
                .entries
        ),
        "ONE;TWO"
    );
    usage(
        &mut model,
        two,
        UsageField::InterfaceCompileDefinitions,
        "$<TARGET_PROPERTY:two,INTERFACE_COMPILE_DEFINITIONS>",
    );
    assert_eq!(
        collect(&model, app, UsageField::CompileDefinitions, &ctx)
            .unwrap_err()
            .to_string(),
        concat!(
            "CMake Error:\n  Error evaluating generator expression:\n\n",
            "    $<TARGET_PROPERTY:two,INTERFACE_COMPILE_DEFINITIONS>\n\n",
            "  Self reference on target \"two\".\n\n\n",
        )
    );
}

#[test]
fn deep_static_chain_preserves_usage_and_file_set_order() {
    use UsageField::*;

    let mut model = model("Linux");
    let private = add(&mut model, "private", TargetKind::StaticLibrary);
    usage(&mut model, private, InterfaceCompileDefinitions, "PRIVATE");
    usage(&mut model, private, InterfaceIncludeDirectories, "/private");
    let mut chain = Vec::new();
    for index in 0..64 {
        let name = format!("lib{index}");
        let id = add(&mut model, &name, TargetKind::StaticLibrary);
        if index == 0 {
            link(&mut model, id, true, &["$<LINK_ONLY:private>"]);
        } else {
            let previous = format!("lib{}", index - 1);
            link(&mut model, id, false, &[&previous, "private"]);
            link(&mut model, id, true, &[&previous, "$<LINK_ONLY:private>"]);
        }
        usage(&mut model, id, CompileDefinitions, "LOCAL");
        if index % 2 == 0 {
            usage(&mut model, id, InterfaceCompileDefinitions, &name);
            usage(
                &mut model,
                id,
                InterfaceIncludeDirectories,
                &format!("/{name}"),
            );
        }
        chain.push(id);
    }
    let set_ids = [63, 1].map(|index| {
        model
            .add_file_set(FileSet {
                target: chain[index],
                name: "sources".into(),
                kind: FileSetKind::Sources,
                scope: UsageScope::Public,
                base_dirs: vec![command_entry("/src", "target_sources", 1)],
                files: vec![command_entry(
                    &format!("/src/lib{index}.c"),
                    "target_sources",
                    2,
                )],
                props: Default::default(),
            })
            .unwrap()
    });
    let app = add(&mut model, "app", TargetKind::Executable);
    link(&mut model, app, false, &["lib63", "lib31"]);
    let other = add(&mut model, "other", TargetKind::Executable);
    link(&mut model, other, false, &["lib63"]);
    let ctx = EvalContext::default();
    let expected: Vec<_> = (0..64)
        .step_by(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let expected_definitions: Vec<_> = expected
        .iter()
        .map(|index| BString::from(format!("lib{index}")))
        .collect();
    {
        let mut resolver = UsageResolver::new(&model);
        let defs = resolver.collect(app, CompileDefinitions, &ctx).unwrap();
        assert_eq!(
            defs.entries
                .into_iter()
                .map(|entry| entry.value)
                .collect::<Vec<_>>(),
            expected_definitions
        );
        let includes = resolver.collect_includes(app, &ctx).unwrap();
        assert_eq!(
            includes
                .into_iter()
                .map(|include| include.path.value)
                .collect::<Vec<_>>(),
            expected
                .iter()
                .map(|index| BString::from(format!("/lib{index}")))
                .collect::<Vec<_>>()
        );
        let names = b"COMPILE_DEFINITIONS";
        let walk = resolver.walk(app, names, &ctx).unwrap();
        let repeat = resolver.walk(app, names, &ctx).unwrap();
        let second = resolver.walk(other, names, &ctx).unwrap();
        assert!(Arc::ptr_eq(&walk, &repeat));
        assert_eq!(
            walk.contributions
                .iter()
                .map(|(owner, _)| *owner)
                .collect::<Vec<_>>(),
            expected
                .iter()
                .map(|&index| chain[index])
                .collect::<Vec<_>>()
        );
        for ((_, entries), (_, other_entries)) in
            walk.contributions.iter().zip(&second.contributions)
        {
            assert!(Arc::ptr_eq(entries, other_entries));
        }
        assert_eq!(
            resolver
                .source_file_sets(app, &ctx)
                .unwrap()
                .into_iter()
                .map(|(id, _, _)| id)
                .collect::<Vec<_>>(),
            set_ids
        );
        let ids = resolver.link_targets(app, &ctx).unwrap();
        assert!(ids.contains(&private));
        assert_eq!(ids.len(), chain.len() + 1);
    }

    link(&mut model, chain[0], true, &["lib63"]);
    let mut resolver = UsageResolver::new(&model);
    let defs = resolver.collect(app, CompileDefinitions, &ctx).unwrap();
    assert_eq!(
        defs.entries
            .into_iter()
            .map(|entry| entry.value)
            .collect::<Vec<_>>(),
        expected_definitions
    );
    assert!(resolver.cycle_count > 0);
    assert!(resolver.memo.is_empty());
    let links = resolver.collect_link_items(other, &ctx).unwrap();
    assert_eq!(links.len(), 129);
    assert_eq!(links.last().unwrap().text.value, "private");
}

#[test]
fn system_public_includes_mark_the_targets_own_matching_paths() {
    use UsageField::*;

    let mut model = model("Linux");
    let lib = add(&mut model, "lib", TargetKind::StaticLibrary);
    let app = add(&mut model, "app", TargetKind::Executable);
    link(&mut model, app, false, &["lib"]);
    prop(&mut model, lib, "SYSTEM", "ON");
    let target = &mut model.target_mut(lib).unwrap().usage;
    let public = command_entry(
        "$<$<CONFIG:Debug>:/public/.>",
        "target_include_directories",
        2,
    );
    for field in [
        IncludeDirectories,
        InterfaceIncludeDirectories,
        InterfaceSystemIncludeDirectories,
    ] {
        target.push(field, public.clone());
    }

    let ordinary = command_entry("/ordinary", "target_include_directories", 3);
    for field in [IncludeDirectories, InterfaceIncludeDirectories] {
        target.push(field, ordinary.clone());
    }
    target.push(
        InterfaceSystemIncludeDirectories,
        command_entry("/ordinary", "set_property", 4),
    );
    target.push(
        IncludeDirectories,
        command_entry("/interface", "target_include_directories", 5),
    );
    let interface = command_entry("/interface", "target_include_directories", 6);
    for field in [
        InterfaceIncludeDirectories,
        InterfaceSystemIncludeDirectories,
    ] {
        target.push(field, interface.clone());
    }
    usage(&mut model, lib, IncludeDirectories, "/target-system");
    prop(
        &mut model,
        lib,
        "SYSTEM_INCLUDE_DIRECTORIES",
        "/target-system",
    );
    let mut resolver = UsageResolver::new(&model);
    let mut includes = |id, config: &str| {
        resolver
            .collect_includes(
                id,
                &EvalContext {
                    config: ConfigId(config.into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .into_iter()
            .map(|include| (include.path.value, include.system))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        includes(lib, "Debug"),
        [
            ("/ordinary".into(), false),
            ("/interface".into(), false),
            ("/public/.".into(), true),
            ("/target-system".into(), true),
        ]
    );
    assert_eq!(
        includes(lib, "Release"),
        [
            ("/ordinary".into(), false),
            ("/interface".into(), false),
            ("/target-system".into(), true),
        ]
    );
    assert_eq!(
        includes(app, "Debug"),
        [
            ("/public/.".into(), true),
            ("/ordinary".into(), true),
            ("/interface".into(), true),
        ]
    );
}

#[test]
fn system_includes_use_imported_defaults_and_explicit_paths() {
    let mut model = model("Linux");
    let parent = model
        .add_directory(
            DirId::ROOT,
            "/src/parent".into(),
            "/build/parent".into(),
            Backtrace::default(),
        )
        .unwrap();
    let directory = &mut model.dir_mut(parent).usage;
    directory.push(
        UsageField::IncludeDirectories,
        BT::new("/dirsys;/local".into(), Backtrace::default()),
    );
    directory.push(
        UsageField::InterfaceSystemIncludeDirectories,
        BT::new("/dirsys".into(), Backtrace::default()),
    );
    let app = add_in(
        &mut model,
        "app",
        TargetKind::Executable,
        TargetOrigin::Normal,
        parent,
    );
    let imported = add_in(
        &mut model,
        "imported",
        TargetKind::InterfaceLibrary,
        TargetOrigin::Imported(ImportedVisibility::Global),
        DirId::ROOT,
    );
    usage(
        &mut model,
        imported,
        UsageField::InterfaceIncludeDirectories,
        "/implicit;/explicit;/local",
    );
    usage(
        &mut model,
        imported,
        UsageField::InterfaceSystemIncludeDirectories,
        "/explicit",
    );
    link(&mut model, app, false, &["imported"]);
    let include_flags = |model: &ProjectModel| {
        collect_includes(model, app, &EvalContext::default())
            .unwrap()
            .into_iter()
            .map(|entry| (entry.path.value, entry.system))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        include_flags(&model),
        vec![
            ("/dirsys".into(), true),
            ("/local".into(), true),
            ("/implicit".into(), true),
            ("/explicit".into(), true)
        ]
    );
    prop(&mut model, app, "NO_SYSTEM_FROM_IMPORTED", "ON");
    assert_eq!(
        include_flags(&model),
        vec![
            ("/local".into(), false),
            ("/implicit".into(), false),
            ("/dirsys".into(), true),
            ("/explicit".into(), true)
        ]
    );
}

#[test]
fn cmp0079_uses_callers_directory_for_literal_and_genex_names() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    let dir = model
        .add_directory(
            DirId::ROOT,
            "/src/other".into(),
            "/build/other".into(),
            Backtrace::default(),
        )
        .unwrap();
    let lib = add_in(
        &mut model,
        "local::lib",
        TargetKind::StaticLibrary,
        TargetOrigin::Imported(ImportedVisibility::Local),
        dir,
    );
    usage(
        &mut model,
        lib,
        UsageField::InterfaceCompileDefinitions,
        "FOUND",
    );
    link(
        &mut model,
        app,
        false,
        &["$<TARGET_NAME_IF_EXISTS:local::lib>"],
    );
    model
        .target_mut(app)
        .unwrap()
        .usage
        .link_libraries
        .as_mut()
        .unwrap()[0]
        .lookup_dir = dir;
    let ctx = EvalContext::default();
    assert!(model.find_target(DirId::ROOT, b"local::lib").is_none());
    assert_eq!(
        values(
            &collect(&model, app, UsageField::CompileDefinitions, &ctx)
                .unwrap()
                .entries
        ),
        "FOUND"
    );
    assert_eq!(
        collect_link_items(&model, app, &ctx).unwrap()[0].kind,
        ResolvedLinkKind::Library(lib)
    );
}

#[test]
fn injections_exclusions_qualifiers_and_link_features() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    let base = add(&mut model, "base", TargetKind::StaticLibrary);
    let injected = add(&mut model, "plugin", TargetKind::StaticLibrary);
    let objects = add(&mut model, "obj", TargetKind::ObjectLibrary);
    let debug = add(&mut model, "dbg", TargetKind::StaticLibrary);
    let release = add(&mut model, "rel", TargetKind::StaticLibrary);
    let _member = add(&mut model, "member", TargetKind::StaticLibrary);
    prop(
        &mut model,
        base,
        "INTERFACE_LINK_LIBRARIES_DIRECT",
        "plugin",
    );
    prop(
        &mut model,
        base,
        "INTERFACE_LINK_LIBRARIES_DIRECT_EXCLUDE",
        "base",
    );
    link(&mut model, injected, true, &["base", "obj"]);
    link(
        &mut model,
        app,
        false,
        &[
            "base",
            "debug",
            "dbg",
            "optimized",
            "rel",
            "general",
            "$<LINK_GROUP:RESCAN,member,$<LINK_LIBRARY:DEFAULT,-lm>>",
        ],
    );
    let ctx = EvalContext {
        config: ConfigId("dEbUg".into()),
        ..Default::default()
    };
    let items = collect_link_items(&model, app, &ctx).unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].kind, ResolvedLinkKind::Library(injected));
    assert_eq!(items[1].kind, ResolvedLinkKind::Library(debug));
    let ResolvedLinkKind::Group { feature, members } = &items[2].kind else {
        panic!("Expected link group")
    };
    assert_eq!(feature, "RESCAN");
    assert_eq!(link_line(members), "member;-lm");
    assert!(
        members
            .get(1)
            .is_some_and(|member| member.feature.is_none())
    );
    assert_eq!(items[3].kind, ResolvedLinkKind::Library(base));

    link(&mut model, app, false, &["obj"]);
    let release_ctx = EvalContext {
        config: ConfigId("Release".into()),
        ..Default::default()
    };
    let items = collect_link_items(&model, app, &release_ctx).unwrap();
    assert_eq!(items[0].kind, ResolvedLinkKind::Objects(objects));
    assert!(
        items
            .iter()
            .any(|item| item.kind == ResolvedLinkKind::Library(release))
    );
}

#[test]
fn deduplication_respects_linker_processing_and_static_policy()
-> Result<(), Box<dyn std::error::Error>> {
    let mut model = model("Darwin");
    model.global.props.set(
        "CMAKE_C_LINK_LIBRARIES_PROCESSING".into(),
        "ORDER=REVERSE;DEDUPLICATION=ALL".into(),
    );
    let app = add(&mut model, "app", TargetKind::Executable);
    let _a = add(&mut model, "a", TargetKind::StaticLibrary);
    let b = add(&mut model, "b", TargetKind::StaticLibrary);
    let _c = add(&mut model, "c", TargetKind::StaticLibrary);
    link(&mut model, b, true, &["a"]);
    link(&mut model, app, false, &["a", "b", "c"]);
    let ctx = EvalContext {
        link_language: Some("C".into()),
        ..EvalContext::default()
    };
    let line =
        |model: &ProjectModel| collect_link_items(model, app, &ctx).map(|items| link_line(&items));
    assert_eq!(line(&model)?, "a;b;c;a");
    model
        .target_mut(app)
        .ok_or("Missing target.")?
        .policies
        .policies
        .set(PolicyId::new(156), PolicyStatus::New)?;
    assert_eq!(line(&model)?, "b;c;a");
    model
        .target_mut(app)
        .ok_or("Missing target.")?
        .policies
        .policies
        .set(PolicyId::new(179), PolicyStatus::New)?;
    assert_eq!(line(&model)?, "a;b;c");
    Ok(())
}

#[test]
fn artifacts_objects_policies_and_toolchain_definitions() {
    let mut model = model("Darwin");
    model.generator = Some(GeneratorKind::NinjaMultiConfig);
    model
        .global
        .props
        .set("CMAKE_C_COMPILER_ID".into(), "AppleClang".into());
    let lib = add(&mut model, "shared", TargetKind::SharedLibrary);
    prop(&mut model, lib, "OUTPUT_NAME", "renamed");
    prop(
        &mut model,
        lib,
        "LIBRARY_OUTPUT_DIRECTORY",
        "out/$<LOWER_CASE:$<CONFIG>>",
    );
    prop(&mut model, lib, "DEBUG_POSTFIX", "_d");
    prop(&mut model, lib, "VERSION", "2.3");
    prop(&mut model, lib, "SOVERSION", "2");
    let objects = add(&mut model, "obj", TargetKind::ObjectLibrary);
    model
        .target_mut(objects)
        .unwrap()
        .sources
        .push(BT::new("x.c;y.cpp;header.h".into(), Backtrace::default()));
    let imported = add_in(
        &mut model,
        "imported",
        TargetKind::StaticLibrary,
        TargetOrigin::Imported(ImportedVisibility::Global),
        DirId::ROOT,
    );
    prop(
        &mut model,
        imported,
        "MAP_IMPORTED_CONFIG_DEBUG",
        "RelWithDebInfo",
    );
    prop(
        &mut model,
        imported,
        "IMPORTED_LOCATION_RELWITHDEBINFO",
        "/vendor/libimported.a",
    );
    model
        .target_mut(lib)
        .unwrap()
        .policies
        .policies
        .set(PolicyId::new(99), PolicyStatus::New)
        .unwrap();
    let config = ConfigId("Debug".into());
    let ctx = EvalContext {
        head: Some(handle(lib)),
        config: config.clone(),
        ..Default::default()
    };
    let mut resolver = UsageResolver::new(&model);
    let path = |kind| {
        resolver
            .artifact(lib, kind, ArtifactPart::Full, &config)
            .unwrap()
    };
    assert_eq!(
        path(ArtifactKind::File),
        "/build/out/debug/librenamed_d.2.3.dylib"
    );
    assert_eq!(
        path(ArtifactKind::LinkerFile),
        "/build/out/debug/librenamed_d.dylib"
    );
    assert_eq!(
        path(ArtifactKind::SonameFile),
        "/build/out/debug/librenamed_d.2.dylib"
    );
    assert_eq!(eval(&mut resolver, b"$<TARGET_FILE_BASE_NAME:shared,POSTFIX:EXCLUDE>;$<TARGET_FILE:imported>;$<TARGET_POLICY:CMP0099>;$<C_COMPILER_ID>;$<PLATFORM_ID>", &ctx).unwrap(), "renamed;/vendor/libimported.a;1;AppleClang;Darwin");
    assert_eq!(
        resolver.target_objects(objects, &config, None).unwrap(),
        "/build/CMakeFiles/obj.dir/Debug/x.c.o;/build/CMakeFiles/obj.dir/Debug/y.cpp.o"
    );
    assert_eq!(
        resolver
            .target_objects(objects, &config, Some(b"y.cpp"))
            .unwrap(),
        "/build/CMakeFiles/obj.dir/Debug/y.cpp.o"
    );
    assert_eq!(
        resolver
            .host(DirId::ROOT)
            .raw_property(handle(objects), b"SOURCES")
            .unwrap(),
        "x.c;y.cpp;header.h"
    );
}

#[test]
fn context_sensitive_diamonds_share_one_interface_value_per_target() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    let mut previous = [app, app];
    for level in 0..18 {
        let names = [format!("left{level}"), format!("right{level}")];
        let current = names
            .each_ref()
            .map(|name| add(&mut model, name, TargetKind::InterfaceLibrary));
        for id in current {
            usage(
                &mut model,
                id,
                UsageField::InterfaceCompileDefinitions,
                "$<CONFIG>",
            );
        }
        let dependencies = names.each_ref().map(String::as_str);
        link(&mut model, previous[0], level != 0, &dependencies);
        if level != 0 {
            link(&mut model, previous[1], true, &dependencies);
        }
        previous = current;
    }

    let ctx = EvalContext {
        config: ConfigId("Debug".into()),
        ..Default::default()
    };
    let mut resolver = UsageResolver::new(&model);
    let result = resolver
        .collect(app, UsageField::CompileDefinitions, &ctx)
        .unwrap();
    assert_eq!(values(&result.entries), "Debug");
    assert_eq!(resolver.memo.len(), 37);
    assert!(resolver.memo.keys().all(|key| key.head.is_none()));
    let value = eval(
        &mut resolver,
        b"$<TARGET_PROPERTY:app,COMPILE_DEFINITIONS>",
        &ctx,
    )
    .unwrap();
    assert_eq!(list::split(&value, list::Empty::Drop).len(), 36);
}

#[test]
fn link_property_preserves_feature_markers_and_original_direct_entries() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    let base = add(&mut model, "base", TargetKind::StaticLibrary);
    let plugin = add(&mut model, "plugin", TargetKind::StaticLibrary);
    prop(
        &mut model,
        base,
        "INTERFACE_LINK_LIBRARIES_DIRECT",
        "plugin",
    );
    prop(
        &mut model,
        base,
        "INTERFACE_LINK_LIBRARIES_DIRECT_EXCLUDE",
        "base",
    );
    link(
        &mut model,
        app,
        false,
        &["base", "$<LINK_LIBRARY:DEFAULT,m;n>"],
    );
    link(&mut model, plugin, true, &["base"]);
    let mut resolver = UsageResolver::new(&model);
    assert_eq!(
        eval(
            &mut resolver,
            b"$<TARGET_PROPERTY:app,LINK_LIBRARIES>",
            &EvalContext::default()
        )
        .unwrap(),
        "base;<LINK_LIBRARY:DEFAULT>;m;n;</LINK_LIBRARY:DEFAULT>;base"
    );
}

#[test]
fn archive_deduplication_keeps_raw_link_flags_in_place() -> Result<(), Box<dyn std::error::Error>> {
    let mut model = model("Darwin");
    model.global.props.set(
        "CMAKE_C_LINK_LIBRARIES_PROCESSING".into(),
        "ORDER=REVERSE;DEDUPLICATION=ALL".into(),
    );
    let app = add(&mut model, "app", TargetKind::Executable);
    let policies = &mut model
        .target_mut(app)
        .ok_or("Missing target.")?
        .policies
        .policies;
    for policy in [156, 179] {
        policies.set(PolicyId::new(policy), PolicyStatus::New)?;
    }
    link(
        &mut model,
        app,
        false,
        &[
            "/tmp/liba.a",
            "-pthread",
            "/tmp/liba.a",
            "-pthread",
            "-framework Foundation",
            "-framework Foundation",
        ],
    );
    let ctx = EvalContext {
        link_language: Some("C".into()),
        ..EvalContext::default()
    };
    let result = collect_link_items(&model, app, &ctx)?;
    assert_eq!(
        link_line(&result),
        "-pthread;/tmp/liba.a;-pthread;-framework Foundation"
    );
    Ok(())
}

#[test]
fn target_property_read_memoizes_layered_diamond() {
    let mut model = model("Linux");
    let root = add(&mut model, "root", TargetKind::InterfaceLibrary);
    let mut parents = vec![root];
    for depth in 0..20 {
        let names = std::array::from_fn::<_, 3, _>(|index| format!("level_{depth}_{index}"));
        let children = names.map(|name| {
            let id = add(&mut model, &name, TargetKind::InterfaceLibrary);
            usage(
                &mut model,
                id,
                UsageField::InterfaceIncludeDirectories,
                &format!("/include/{name}"),
            );
            (name, id)
        });
        for parent in parents {
            link(
                &mut model,
                parent,
                true,
                &children.each_ref().map(|(name, _)| name.as_str()),
            );
        }
        parents = children.into_iter().map(|(_, id)| id).collect();
    }
    let mut resolver = UsageResolver::new(&model);
    let expr =
        rcmake_genex::parse(b"$<TARGET_PROPERTY:root,INTERFACE_INCLUDE_DIRECTORIES>").unwrap();
    let run = |resolver: &mut UsageResolver<'_>| {
        let (result, _) = rcmake_genex::evaluate(
            &expr,
            &EvalContext::default(),
            &mut resolver.host(DirId::ROOT),
        )
        .unwrap();
        result
    };
    use rcmake_host::{Host, NativeHost};
    let clock = NativeHost::new().unwrap();
    let start = clock.monotonic();
    let result = run(&mut resolver);
    assert!(clock.monotonic().saturating_sub(start) < std::time::Duration::from_secs(1));
    let paths = rcmake_base::list::split(&result, rcmake_base::list::Empty::Drop);
    assert_eq!(paths.len(), 60);
    let expected = (0..20)
        .map(|depth| format!("/include/level_{depth}_0"))
        .chain(
            (0..20)
                .rev()
                .flat_map(|depth| [1, 2].map(|index| format!("/include/level_{depth}_{index}"))),
        )
        .map(BString::from)
        .collect::<Vec<_>>();
    assert_eq!(paths, expected);
    let cached = resolver
        .memo
        .keys()
        .filter(|key| {
            key.property_read && key.property.as_ref() == b"INTERFACE_INCLUDE_DIRECTORIES"
        })
        .count();
    assert_eq!(cached, 61);
    assert_eq!(run(&mut resolver), result);
}

#[test]
fn link_feature_override_scan_runs_on_first_use() {
    let mut model = model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    add(&mut model, "lib", TargetKind::StaticLibrary);

    let mut resolver = UsageResolver::new(&model);
    assert_eq!(resolver.has_link_feature_overrides, None);
    assert!(!resolver.has_link_feature_overrides());
    assert_eq!(resolver.has_link_feature_overrides, Some(false));

    prop(&mut model, app, "LINK_LIBRARY_OVERRIDE_lib", "DEFAULT");
    let mut resolver = UsageResolver::new(&model);
    // A worker template computes the flag, so that workers do not scan again.
    let template = resolver.worker_template();
    assert_eq!(template.has_link_feature_overrides, Some(true));
    assert!(resolver.has_link_feature_overrides());
    assert!(template.build(None, false).has_link_feature_overrides());

    let mut model = self::model("Linux");
    let app = add(&mut model, "app", TargetKind::Executable);
    prop(&mut model, app, "LINK_LIBRARY_OVERRIDE", "DEFAULT,lib");
    assert!(UsageResolver::new(&model).has_link_feature_overrides());
}

#[test]
fn plain_session_forgets_compatible_properties_of_earlier_queries()
-> Result<(), Box<dyn std::error::Error>> {
    let mut model = model("Darwin");
    let dep = add(&mut model, "dep", TargetKind::StaticLibrary);
    prop(&mut model, dep, "COMPATIBLE_INTERFACE_BOOL", "FOO");
    prop(&mut model, dep, "INTERFACE_FOO", "ON");
    let lib = add(&mut model, "lib", TargetKind::SharedLibrary);
    link(&mut model, lib, false, &["dep"]);
    let expression = BString::from("$<$<BOOL:$<TARGET_PROPERTY:FOO>>:/on>/lib");
    prop(
        &mut model,
        lib,
        "INSTALL_NAME_DIR",
        "$<$<BOOL:$<TARGET_PROPERTY:FOO>>:/on>/lib",
    );
    let target = model.target(lib).ok_or("missing lib")?.clone();
    let config = ConfigId::default();
    let artifacts = crate::ArtifactSet::default();
    let ctx = EvalContext {
        config: config.clone(),
        head: Some(handle(lib)),
        ..EvalContext::default()
    };
    // The record that a `$<LINK_ONLY:...>` link walk of `lib` leaves when it
    // reads the compatible property `FOO` and `lib` does not set it.
    let poison = |session: &mut UsageResolver<'_>| {
        session
            .compatible
            .implied
            .entry((lib, config.clone()))
            .or_default()
            .insert("FOO".into());
    };
    let install_name = |usage: &mut UsageResolver<'_>| {
        crate::lower::install_name_dir(&model, &target, &artifacts, &config, Some(b"/p"), usage)
            .map_err(|error| error.to_string())
    };
    let fresh = install_name(&mut UsageResolver::new(&model));
    assert!(fresh.is_ok(), "{fresh:?}");

    // The record changes the result of a session that keeps it.
    let mut shared = UsageResolver::new(&model);
    let plain = shared.plain();
    plain.link_targets(lib, &ctx)?;
    poison(&mut *plain);
    let kept = plain
        .eval_ide_property(lib, b"INSTALL_NAME_DIR", &expression, &ctx)
        .map_err(|error| error.to_string());
    let clean = UsageResolver::new(&model)
        .eval_ide_property(lib, b"INSTALL_NAME_DIR", &expression, &ctx)
        .map_err(|error| error.to_string());
    assert_ne!(kept, clean);

    // `plain` starts each query clean, so the record does not reach the
    // next `INSTALL_NAME_DIR` evaluation.
    if let Some(session) = shared.plain.as_deref_mut() {
        poison(session);
    }
    assert_eq!(install_name(&mut shared), fresh);
    assert!(
        shared
            .plain
            .as_deref()
            .is_some_and(|session| session.compatible.implied.is_empty())
    );
    Ok(())
}

fn sources(model: &mut ProjectModel, id: TargetId, value: &str) {
    model
        .target_mut(id)
        .unwrap()
        .sources
        .push(BT::new(value.into(), Backtrace::default()));
}

#[test]
fn objects_memo_reuses_object_lists_and_matches_a_new_session() {
    let mut model = model("Linux");
    let objects = add(&mut model, "obj", TargetKind::ObjectLibrary);
    sources(&mut model, objects, "a.c;b.c");
    let app = add(&mut model, "app", TargetKind::Executable);
    sources(&mut model, app, "$<TARGET_OBJECTS:obj>;main.c");
    let archive = add(&mut model, "archive", TargetKind::StaticLibrary);
    sources(&mut model, archive, "$<TARGET_OBJECTS:obj>;lib.c");
    let config = ConfigId("Debug".into());
    let fresh =
        |id, filter: Option<&[u8]>| UsageResolver::new(&model).target_objects(id, &config, filter);
    let resolver = UsageResolver::new(&model).with_objects_memo();
    let hits = || {
        resolver
            .objects_memo
            .as_ref()
            .map_or(0, |memo| memo.borrow().hits)
    };

    let first = resolver.target_objects(objects, &config, None);
    assert_eq!(
        first,
        Some(BString::from(
            "/build/CMakeFiles/obj.dir/a.c.o;/build/CMakeFiles/obj.dir/b.c.o"
        ))
    );
    assert_eq!(hits(), 0);
    assert_eq!(resolver.target_objects(objects, &config, None), first);
    assert_eq!(hits(), 1);
    // A consumer that expands `$<TARGET_OBJECTS:obj>` in its sources reads
    // the kept list through a fork of the session.
    for consumer in [app, archive] {
        assert_eq!(
            resolver.target_objects(consumer, &config, None),
            fresh(consumer, None)
        );
    }
    assert_eq!(hits(), 3);
    // A source filter gives a partial list, which the memo does not keep or use.
    assert_eq!(
        resolver.target_objects(objects, &config, Some(b"b.c")),
        fresh(objects, Some(b"b.c"))
    );
    assert_eq!(hits(), 3);
    // Another configuration is another key.
    let release = ConfigId("Release".into());
    assert_eq!(
        resolver.target_objects(objects, &release, None),
        UsageResolver::new(&model).target_objects(objects, &release, None)
    );
    assert_eq!(hits(), 3);
}

#[test]
fn objects_memo_keeps_no_list_from_a_property_cycle() {
    let mut model = model("Linux");
    let first = add(&mut model, "first", TargetKind::ObjectLibrary);
    sources(&mut model, first, "first.c;$<TARGET_OBJECTS:second>");
    let second = add(&mut model, "second", TargetKind::ObjectLibrary);
    sources(&mut model, second, "second.c;$<TARGET_OBJECTS:first>");
    let config = ConfigId("Debug".into());
    let fresh = |id| UsageResolver::new(&model).target_objects(id, &config, None);
    for order in [
        [first, second, first, second],
        [second, first, second, first],
    ] {
        let resolver = UsageResolver::new(&model).with_objects_memo();
        for id in order {
            assert_eq!(resolver.target_objects(id, &config, None), fresh(id));
        }
        let memo = resolver.objects_memo.as_ref().map(|memo| memo.borrow());
        assert!(memo.is_some_and(|memo| memo.objects.is_empty()));
    }
}

#[test]
fn objects_memo_keeps_no_list_read_through_a_property_of_another_target() {
    // `a` reads the sources of `b`, `b` lists the objects of `c`, and `c`
    // reads the sources of `b` again. The second read of `b` is a cycle for
    // the evaluation of `a`, but not for a later query of `c` alone.
    let mut model = model("Linux");
    let a = add(&mut model, "a", TargetKind::ObjectLibrary);
    sources(&mut model, a, "a.c;$<TARGET_PROPERTY:b,SOURCES>");
    let b = add(&mut model, "b", TargetKind::ObjectLibrary);
    sources(&mut model, b, "b.c;$<TARGET_OBJECTS:c>");
    let c = add(&mut model, "c", TargetKind::ObjectLibrary);
    sources(&mut model, c, "c.c;$<TARGET_PROPERTY:b,SOURCES>");
    let config = ConfigId("Debug".into());
    let fresh = |id| UsageResolver::new(&model).target_objects(id, &config, None);
    let resolver = UsageResolver::new(&model).with_objects_memo();
    assert_eq!(resolver.target_objects(a, &config, None), fresh(a));
    let alone = resolver.target_objects(c, &config, None);
    assert_eq!(alone, fresh(c));
    assert!(
        alone
            .as_ref()
            .is_some_and(|objects| objects.windows(5).any(|part| part == b"b.c.o"))
    );
    let memo = resolver.objects_memo.as_ref().map(|memo| memo.borrow());
    assert!(memo.is_some_and(|memo| memo.objects.is_empty() && memo.hits == 0));
}

#[test]
fn objects_memo_skips_sources_that_can_vary_between_evaluations() {
    let mut model = model("Linux");
    let random = add(&mut model, "random", TargetKind::ObjectLibrary);
    sources(
        &mut model,
        random,
        "fixed.c;$<STRING:RANDOM,RANDOM_SEED:7,LENGTH:8,ALPHABET:ab>.c",
    );
    let config = ConfigId("Debug".into());
    let resolver = UsageResolver::new(&model).with_objects_memo();
    for _ in 0..2 {
        let objects = resolver.target_objects(random, &config, None);
        assert_eq!(
            objects,
            UsageResolver::new(&model).target_objects(random, &config, None)
        );
        assert!(
            objects
                .as_ref()
                .is_some_and(|objects| objects.windows(7).any(|part| part == b"fixed.c"))
        );
    }
    let memo = resolver.objects_memo.as_ref().map(|memo| memo.borrow());
    assert!(memo.is_some_and(|memo| memo.objects.is_empty() && memo.hits == 0));
}

#[test]
fn objects_memo_static_rule_follows_the_model() {
    use UsageField::*;

    // A model with a plain archive `base` and an archive `top` that links it.
    let build = |change: &dyn Fn(&mut ProjectModel, TargetId, TargetId)| {
        let mut model = model("Linux");
        let base = add(&mut model, "base", TargetKind::StaticLibrary);
        sources(&mut model, base, "base.c");
        let top = add(&mut model, "top", TargetKind::StaticLibrary);
        sources(&mut model, top, "top.c");
        link(&mut model, top, false, &["base"]);
        link(&mut model, top, true, &["base"]);
        change(&mut model, base, top);
        let memo = artifacts::ObjectsMemo::new(&model);
        let is_static = |id| {
            model
                .target(id)
                .is_some_and(|target| memo.is_static(target))
        };
        (is_static(base), is_static(top))
    };
    assert_eq!(build(&|_, _, _| {}), (true, true));
    // A dependency that gives interface sources makes a linking target
    // non-static. A target without link items stays static.
    assert_eq!(
        build(&|model, base, _| usage(model, base, InterfaceSources, "/src/extra.c")),
        (true, false)
    );
    assert_eq!(
        build(&|model, base, _| prop(model, base, "INTERFACE_SOURCES", "/src/extra.c")),
        (true, false)
    );
    // A generator expression in any link item makes each linking target
    // non-static, as `$<LINK_ONLY:...>` for a private archive dependency does.
    assert_eq!(
        build(&|model, base, _| link(model, base, true, &["$<LINK_ONLY:m>"])),
        (true, false)
    );
    // An expression in the sources, a file set, or an expression in an
    // `OBJECT_NAME` of the directory makes the target itself non-static.
    assert_eq!(
        build(&|model, _, top| sources(model, top, "$<$<CONFIG:Debug>:debug.c>")),
        (true, false)
    );
    assert_eq!(
        build(&|model, base, _| {
            model
                .add_file_set(FileSet {
                    target: base,
                    name: "shared".into(),
                    kind: FileSetKind::Sources,
                    scope: UsageScope::Interface,
                    base_dirs: vec![command_entry("/src", "target_sources", 1)],
                    files: vec![command_entry("/src/shared.c", "target_sources", 1)],
                    props: Default::default(),
                })
                .unwrap();
        }),
        (false, false)
    );
    assert_eq!(
        build(&|model, _, _| {
            model
                .dir_mut(DirId::ROOT)
                .source_props
                .entry("/src/top.c".into())
                .or_default()
                .set("OBJECT_NAME".into(), "$<CONFIG>.o".into());
        }),
        (false, false)
    );
    // A link injection property is evaluated by every link walk.
    assert_eq!(
        build(&|model, base, _| prop(model, base, "INTERFACE_LINK_LIBRARIES_DIRECT", "m")),
        (false, false)
    );
}

#[test]
fn sources_query_reports_an_invalid_expression_in_a_dependency_link_interface() {
    let mut model = model("Linux");
    let base = add(&mut model, "base", TargetKind::StaticLibrary);
    sources(&mut model, base, "base.c");
    link(&mut model, base, true, &["$<NOT_A_GENERATOR_EXPRESSION:x>"]);
    let top = add(&mut model, "top", TargetKind::StaticLibrary);
    sources(&mut model, top, "top.c");
    link(&mut model, top, false, &["base"]);
    let ctx = EvalContext::default();
    let mut resolver = UsageResolver::new(&model);
    let error = resolver
        .collect_property(top, b"SOURCES", &ctx)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("did not evaluate to a known generator expression"),
        "{error}"
    );
    let config = ConfigId("Debug".into());
    let memoized = UsageResolver::new(&model).with_objects_memo();
    assert_eq!(memoized.target_objects(top, &config, None), None);
}

/// A Windows model whose C linker writes PDB files.
fn pdb_model() -> ProjectModel {
    let mut model = model("Windows");
    model
        .global
        .props
        .set("CMAKE_C_LINKER_SUPPORTS_PDB".into(), "ON".into());
    model
}

/// An executable that links as C.
fn pdb_executable(model: &mut ProjectModel, name: &str) -> TargetId {
    let id = add(model, name, TargetKind::Executable);
    prop(model, id, "LINKER_LANGUAGE", "C");
    id
}

/// Look up the PDB file name of `id` twice in one session that records artifact name
/// cycles. Return both names and the recorded cycle messages.
fn pdb_names_twice(model: &ProjectModel, id: TargetId) -> (Vec<Option<BString>>, Vec<String>) {
    let mut resolver = UsageResolver::new(model);
    resolver.record_artifact_cycles();
    let config = ConfigId("Debug".into());
    let names = (0..2)
        .map(|_| resolver.artifact(id, ArtifactKind::PdbFile, ArtifactPart::Name, &config))
        .collect();
    let errors = resolver
        .take_artifact_cycle_errors()
        .into_iter()
        .map(|(_, error)| error.to_string())
        .collect();
    (names, errors)
}

/// `cmGeneratorTarget::GetPDBOutputName` stores the finished name over the empty name of
/// the lookup in progress. For `prefix$<TARGET_PDB_FILE_NAME:t>` the inner lookup reports
/// the cycle and gets the empty name, and the outer lookup finishes with a nonempty name.
/// A later lookup gets that name and reports nothing.
#[test]
fn a_pdb_name_cycle_with_a_nonempty_result_keeps_the_finished_name() {
    let mut model = pdb_model();
    let t = pdb_executable(&mut model, "t");
    prop(&mut model, t, "PDB_NAME", "prefix$<TARGET_PDB_FILE_NAME:t>");
    let (names, errors) = pdb_names_twice(&model, t);
    assert_eq!(errors.len(), 1, "{errors:?} {names:?}");
    assert!(
        errors[0].contains("Target 't' PDB_NAME depends on itself."),
        "{errors:?}"
    );
    // The inner `$<TARGET_PDB_FILE_NAME:t>` is `.pdb` around the empty name.
    let finished = Some(BString::from("prefix.pdb.pdb"));
    assert_eq!(names, [finished.clone(), finished]);
}

/// `empty1` of upstream `GenEx-TARGET_FILE/PDB_NAME-recursion.cmake` finishes with the
/// nonempty name `.pdb`, so a later lookup gets that name and reports nothing. The
/// resolve tests in `artifact_cycles` check the reports of both upstream targets.
#[test]
fn pdb_name_recursion_of_empty1_keeps_the_name_that_cmake_stores() {
    let mut model = pdb_model();
    let empty1 = pdb_executable(&mut model, "empty1");
    prop(
        &mut model,
        empty1,
        "PDB_NAME",
        "$<TARGET_PDB_FILE_NAME:empty1>",
    );
    let (names, errors) = pdb_names_twice(&model, empty1);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("Target 'empty1' PDB_NAME depends on itself."),
        "{errors:?}"
    );
    let finished = Some(BString::from(".pdb.pdb"));
    assert_eq!(names, [finished.clone(), finished]);
}
