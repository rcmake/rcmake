use std::collections::BTreeMap;

use wefti_base::BString;
use wefti_genex::ConfigId;
use wefti_model::{FileSet, ProjectModel, Target};
use wefti_resolve::usage::UsageResolver;

use crate::GenError;

pub(crate) use wefti_resolve::file_sets::options_for_set;

pub(crate) fn set_files(
    model: &ProjectModel,
    usage: &mut UsageResolver<'_>,
    target: &Target,
    set: &FileSet,
    config: &ConfigId,
) -> Result<BTreeMap<BString, Vec<(BString, BString)>>, GenError> {
    wefti_resolve::file_sets::set_files(model, usage, target, set, config)
        .map_err(|error| GenError::Invalid(error.to_string().into()))
}
