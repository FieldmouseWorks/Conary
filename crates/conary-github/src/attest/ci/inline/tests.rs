use super::*;

#[test]
fn splices_head_inline_cfg_test_onto_base_non_test_code() {
    let base = "pub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() { assert_eq!(super::f(), 1); }\n}\n";
    let head = "pub fn f() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn new() { assert_eq!(super::f(), 2); }\n}\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    assert!(got.removed_control.is_none());
    assert!(got.changes_non_test);
    let spliced = got.spliced.unwrap();
    assert!(spliced.contains("pub fn f() -> u32 { 1 }"));
    assert!(!spliced.contains("pub fn f() -> u32 { 2 }"));
    assert!(spliced.contains("fn new()"));
    assert!(!spliced.contains("fn old()"));
}

#[test]
fn detects_spaced_raw_unicode_and_cfg_attr_tests_while_preserving_prod_cfg_attr() {
    // Astra P1 #5: `# [test]`, `#[r#test]`, and Unicode `mod café` must all be detected.
    assert!(has_inline_tests("# [test]\nfn spaced() {}\n"));
    assert!(has_inline_tests("#[r#test]\nfn raw_attr() {}\n"));
    assert!(has_inline_tests(
        "mod café {\n    #[test]\n    fn u() {}\n}\n"
    ));
    assert!(has_inline_tests("#[cfg_attr(test, test)]\nfn ca() {}\n"));

    // Astra P1 #6: `#[cfg_attr(test, allow(dead_code))]` leaves its function in
    // production and MUST NOT be stripped as test-only.
    let base = "#[cfg_attr(test, allow(dead_code))]\npub fn prod() -> u32 { 1 }\n";
    let head = "#[cfg_attr(test, allow(dead_code))]\npub fn prod() -> u32 { 2 }\n#[cfg(test)]\nmod tests { #[test] fn t() { assert_eq!(super::prod(), 2); } }\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    assert!(
        got.changes_non_test,
        "editing a #[cfg_attr(test, allow(...))] production fn must mark changes_non_test"
    );
    let spliced = got.spliced.unwrap();
    assert!(spliced.contains("pub fn prod() -> u32 { 1 }"));
    assert!(!spliced.contains("pub fn prod() -> u32 { 2 }"));
}

#[test]
fn partial_inline_helper_deletion_emits_removed_control_and_restored_tree() {
    // Astra P1 #7: removing `fn helper()` while retaining/editing another test
    // must produce deletion control trees so compile failure from the removal
    // cannot spoof a negative catch.
    let base = "pub fn f() -> u32 { 1 }\n#[cfg(test)]\nfn helper() -> u32 { 1 }\n#[cfg(test)]\n#[test]\nfn kept() { assert_eq!(helper(), 1); }\n";
    let head = "pub fn f() -> u32 { 2 }\n#[cfg(test)]\n#[test]\nfn kept() { assert_eq!(2, 2); }\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    let removed_ctrl = got
        .removed_control
        .expect("removing helper() beside retained test must emit removed_control");
    assert!(!removed_ctrl.contains("fn helper()"));
    assert!(removed_ctrl.contains("assert_eq!(helper(), 1)"));
    let restored = got.restored_tree.expect("must emit restored_tree");
    assert!(restored.contains("fn helper()"));
    assert!(restored.contains("assert_eq!(2, 2)"));
}

#[test]
fn handles_grouped_use_raw_strings_comments_and_unicode_nested_mod() {
    let base = "mod café {\n    pub fn f() -> u32 { 1 }\n}\n";
    let head = "mod café {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    use std::collections::{HashMap, HashSet};\n    #[cfg(test)]\n    mod t { #[test] fn k() { assert_eq!(super::f(), 2); } }\n}\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    assert!(got.changes_non_test);
    let spliced = got.spliced.unwrap();
    assert!(spliced.contains("pub fn f() -> u32 { 1 }"));
    assert!(!spliced.contains("pub fn f() -> u32 { 2 }"));
    assert!(spliced.contains("use std::collections::{HashMap, HashSet};"));
    let mod_end = spliced.rfind('}').unwrap();
    let test_pos = spliced.find("fn k()").unwrap();
    assert!(test_pos < mod_end);
}

#[test]
fn refuses_new_nested_scope_and_duplicate_nested_module_scopes() {
    let base_no_mod = "pub fn root() {}\n";
    let head_new_mod =
        "pub fn root() {}\nmod fresh {\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n";
    let err = analyze(base_no_mod, head_new_mod).unwrap_err();
    assert!(err.contains("new nested module"), "{err}");

    // Astra P2: duplicate cfg-gated modules `mod imp` must fail closed rather
    // than splicing Unix tests into the Windows module.
    let base_dup = "#[cfg(unix)]\nmod imp {\n    pub fn f() -> u32 { 1 }\n}\n#[cfg(windows)]\nmod imp {\n    pub fn f() -> u32 { 1 }\n}\n";
    let head_dup = "#[cfg(unix)]\nmod imp {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n#[cfg(windows)]\nmod imp {\n    pub fn f() -> u32 { 1 }\n}\n";
    let err2 = analyze(base_dup, head_dup).unwrap_err();
    assert!(err2.contains("ambiguous duplicate nested module"), "{err2}");
}

#[test]
fn external_mod_tests_declaration_and_default_generic_struct_are_handled_cleanly() {
    let base = "pub fn f() {}\n#[cfg(test)]\nmod tests;\n";
    let head = "pub fn f() {}\n#[cfg(test)]\n#[path = \"other.rs\"]\nmod tests;\n";
    let got = analyze(base, head).unwrap();
    assert!(!got.adds_tests);
    assert!(got.changes_non_test);
    assert!(got.spliced.is_none());

    let base_s = "pub struct Boxed<T = u8> { pub inner: T }\n";
    let head_s = "pub struct Boxed<T = u16> { pub inner: T }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn check() { let _ = super::Boxed { inner: 1u16 }; }\n}\n";
    let got_s = analyze(base_s, head_s).unwrap();
    assert!(got_s.adds_tests);
    assert!(got_s.spliced.unwrap().contains("pub struct Boxed<T = u8>"));
}
