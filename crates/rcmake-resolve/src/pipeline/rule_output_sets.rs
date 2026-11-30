use std::borrow::Cow;

use rcmake_base::{BString, ByteSlice, list};
use rcmake_model::{BT, FileSet, FileSetId, FileSetKind, ProjectModel, TargetId};

use crate::ResolveError;

/// The change that a rule output file set makes to a model.
enum OutputSet {
    /// Give an existing output file set these base directories.
    BaseDirs(FileSetId, Vec<BT<BString>>),
    /// Add the output file set.
    Add(FileSet),
}

/// Give each target the output file set that a custom rule of an input file
/// set names. Copy the model only for the first change, and change a copy that
/// an earlier pass made in place.
pub(super) fn prepare(model: &mut Cow<'_, ProjectModel>) -> Result<(), ResolveError> {
    let inputs: Vec<(TargetId, FileSetId)> = model
        .targets()
        .flat_map(|(target_id, target)| target.file_sets.iter().map(move |&id| (target_id, id)))
        .collect();
    for (target_id, input_id) in inputs {
        // Each change reads the model with the changes before it, as an output
        // file set of an earlier input can be the output of this one.
        let Some(change) = output_set(model, target_id, input_id) else {
            continue;
        };
        let model = model.to_mut();
        match change {
            OutputSet::BaseDirs(id, base_dirs) => {
                if let Some(set) = model.file_set_mut(id) {
                    set.base_dirs = base_dirs;
                }
            }
            OutputSet::Add(set) => {
                model
                    .add_file_set(set)
                    .map_err(|error| ResolveError::Message(error.to_string().into()))?;
            }
        }
    }
    Ok(())
}

/// Return the change that the rule of input file set `input_id` of target
/// `target_id` makes, if any.
fn output_set(model: &ProjectModel, target_id: TargetId, input_id: FileSetId) -> Option<OutputSet> {
    let target = model.target(target_id)?;
    let input = model.file_set(input_id)?;
    let rule_name = input.props.get(b"_RCMAKE_RULE")?;
    let input_dir_id = model.file_set_rule_dir(input_id).unwrap_or(target.dir);
    let input_dir = model.dir(input_dir_id);
    let rule = model.custom_rule(input_dir_id, rule_name)?;
    let output = rule.get(b"OUTPUT_FILE_SET")?;
    let entries = list::split(output, list::Empty::Keep);
    let [name, kind] = entries.as_slice() else {
        return None;
    };
    let variables = [
        (b"<RULE>".as_slice(), rule_name.as_slice()),
        (b"<TARGET>", target.name.as_slice()),
        (b"<FILE_SET>", input.name.as_slice()),
    ];
    let name = expand(name.clone(), &variables);
    if name.contains(&b'<') || name.contains(&b'>') {
        return None;
    }
    let kind = FileSetKind::from_name(kind).unwrap_or(if kind == "SYCL_HEADERS" {
        FileSetKind::Headers
    } else {
        FileSetKind::Sources
    });
    let output_id = target
        .file_sets
        .iter()
        .copied()
        .find(|&id| model.file_set(id).is_some_and(|set| set.name == name));
    if output_id
        .and_then(|id| model.file_set(id))
        .is_some_and(|set| set.kind != kind || !set.base_dirs.is_empty())
    {
        return None;
    }
    let output_dir = model.dir(target.dir);
    let directories = [
        (
            b"<CURRENT_SOURCE_DIR>".as_slice(),
            input_dir.source_dir.as_slice(),
        ),
        (b"<CURRENT_BINARY_DIR>", input_dir.binary_dir.as_slice()),
        (
            b"<OUTPUT_CURRENT_SOURCE_DIR>",
            output_dir.source_dir.as_slice(),
        ),
        (
            b"<OUTPUT_CURRENT_BINARY_DIR>",
            output_dir.binary_dir.as_slice(),
        ),
    ];
    let raw = rule
        .get(b"OUTPUT_FILE_SET_BASE_DIRS")
        .cloned()
        .unwrap_or_else(|| "<CURRENT_BINARY_DIR>".into());
    let bases = expand(expand(raw, &variables), &directories);
    let base_dirs = list::split(&bases, list::Empty::Drop)
        .into_iter()
        .map(|dir| BT::new(dir, target.backtrace.clone()))
        .collect();
    Some(match output_id {
        Some(id) => OutputSet::BaseDirs(id, base_dirs),
        None => OutputSet::Add(FileSet {
            target: target_id,
            name,
            kind,
            scope: input.scope,
            base_dirs,
            files: Vec::new(),
            props: Default::default(),
        }),
    })
}

fn expand(mut value: BString, variables: &[(&[u8], &[u8])]) -> BString {
    for &(marker, replacement) in variables {
        let extra = replacement.len().saturating_sub(marker.len());
        let growth = value.find_iter(marker).count().saturating_mul(extra);
        if value.len().saturating_add(growth) > 65_536 {
            break;
        }
        value = value.replace(marker, replacement).into();
    }
    value
}
