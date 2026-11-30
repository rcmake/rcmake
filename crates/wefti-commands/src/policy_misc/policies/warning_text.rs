use wefti_base::BString;
use wefti_diag::PolicyId;

pub(super) fn body(id: PolicyId) -> BString {
    id.warning_text().into()
}
