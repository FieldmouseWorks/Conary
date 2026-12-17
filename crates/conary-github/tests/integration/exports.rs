//! Verifies public `layout` export re-exported from `conary-github`.
use conary_github::layout;

#[test]
fn layout_reexport_matches_conary_core() {
    assert_eq!(layout::WRITABLE_FILES, conary_core::layout::WRITABLE_FILES);
    assert_eq!(layout::REPLACED_FILES, conary_core::layout::REPLACED_FILES);
    assert_eq!(layout::WRITABLE_DIRS, conary_core::layout::WRITABLE_DIRS);
    assert_eq!(layout::PRIVATE_DIRS, conary_core::layout::PRIVATE_DIRS);
}
