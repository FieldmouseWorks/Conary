use super::*;

#[test]
fn splices_head_inline_cfg_test_onto_base_non_test_code() {
    let base = "pub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() { assert_eq!(super::f(), 1); }\n}\n";
    let head = "pub fn f() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn new() { assert_eq!(super::f(), 2); }\n}\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    assert!(got.changes_non_test);
    let spliced = got.spliced.unwrap();
    assert!(spliced.contains("pub fn f() -> u32 { 1 }"));
    assert!(!spliced.contains("pub fn f() -> u32 { 2 }"));
    assert!(spliced.contains("fn new()"));
    assert!(!spliced.contains("fn old()"));
}

#[test]
fn detects_spaced_raw_unicode_decomposed_and_cfg_attr_all_tests() {
    assert!(has_inline_tests("# [test]\nfn spaced() {}\n"));
    assert!(has_inline_tests("#[r#test]\nfn raw_attr() {}\n"));
    assert!(has_inline_tests(
        "mod café {\n    #[test]\n    fn u() {}\n}\n"
    ));
    // Astra Round-3 P1 #3: decomposed Unicode combining mark `cafe\u{301}` and `#[cfg_attr(all(), test)]`.
    assert!(has_inline_tests(
        "mod cafe\u{301} {\n    #[test]\n    fn u() {}\n}\n"
    ));
    assert!(has_inline_tests("#[cfg_attr(test, test)]\nfn ca() {}\n"));
    assert!(has_inline_tests(
        "#[cfg_attr(all(), test)]\nfn always() {}\n"
    ));
}

#[test]
fn cfg_attr_with_allow_or_cfg_test_preserves_production_code() {
    // Astra Round-2 P1 #6 & Round-3 P1 #4: both `#[cfg_attr(test, allow(...))]`
    // and `#[cfg_attr(test, cfg(test))]` leave their function compiled in
    // production when `not(test)`, so editing them MUST mark `changes_non_test`.
    for attr in [
        "#[cfg_attr(test, allow(dead_code))]",
        "#[cfg_attr(test, cfg(test))]",
    ] {
        let base = format!("{attr}\npub fn prod() -> u32 {{ 1 }}\n");
        let head = format!(
            "{attr}\npub fn prod() -> u32 {{ 2 }}\n\n#[cfg(test)]\nmod tests {{ #[test] fn t() {{ assert_eq!(super::prod(), 2); }} }}\n"
        );
        let got = analyze(&base, &head).unwrap();
        assert!(got.adds_tests, "{attr}");
        assert!(got.changes_non_test, "{attr} must keep prod change visible");
        let spliced = got.spliced.unwrap();
        assert!(spliced.contains("pub fn prod() -> u32 { 1 }"), "{attr}");
        assert!(!spliced.contains("pub fn prod() -> u32 { 2 }"), "{attr}");
    }
}

#[test]
fn separating_blank_line_before_added_test_is_tests_only() {
    // Astra Round-3 P2: adding `\n\n#[cfg(test)]\nmod tests { ... }` to an
    // untouched production file must keep `changes_non_test == false`.
    let base = "pub fn f() -> u32 { 1 }\n";
    let head = "pub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert_eq!(super::f(), 1); }\n}\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    assert!(!got.changes_non_test);
}

#[test]
fn partial_helper_deletion_top_level_and_inside_retained_test_mod_emits_control_trees() {
    // Top-level helper deletion beside retained test.
    let base = "pub fn f() -> u32 { 1 }\n#[cfg(test)]\nfn helper() -> u32 { 1 }\n#[cfg(test)]\n#[test]\nfn kept() { assert_eq!(helper(), 1); }\n";
    let head = "pub fn f() -> u32 { 2 }\n#[cfg(test)]\n#[test]\nfn kept() { assert_eq!(2, 2); }\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    let removed_ctrl = got
        .removed_control
        .expect("top-level helper removal must emit removed_control");
    assert!(!removed_ctrl.contains("fn helper()"));
    let restored = got.restored_tree.expect("must emit restored_tree");
    assert!(restored.contains("fn helper()"));
    assert!(restored.contains("assert_eq!(2, 2)"));

    // Astra Round-3 P1 #5: helper deleted INSIDE a retained `#[cfg(test)] mod fixtures`.
    let base_mod = "pub fn f() -> u32 { 1 }\n#[cfg(test)]\nmod fixtures {\n    pub fn helper() -> u32 { 1 }\n    #[test]\n    fn a() { assert_eq!(helper(), 1); }\n}\n";
    let head_mod = "pub fn f() -> u32 { 2 }\n#[cfg(test)]\nmod fixtures {\n    #[test]\n    fn a() { assert_eq!(2, 2); }\n}\n";
    let got_mod = analyze(base_mod, head_mod).unwrap();
    assert!(got_mod.adds_tests);
    let mod_removed = got_mod
        .removed_control
        .expect("inner helper deletion in retained mod must emit removed_control");
    assert!(!mod_removed.contains("pub fn helper()"));
    assert!(mod_removed.contains("assert_eq!(helper(), 1)"));
    let mod_restored = got_mod.restored_tree.expect("must emit restored_tree");
    assert!(mod_restored.contains("pub fn helper()"));
    assert!(mod_restored.contains("assert_eq!(2, 2)"));
}

#[test]
fn unchanged_macro_rules_stays_above_its_callers_when_splicing() {
    // Astra Round-3 P1 #7: unchanged `#[cfg(test)] macro_rules!` must remain
    // in place above its callers rather than being relocated to EOF.
    let base = "#[cfg(test)]\nmacro_rules! check_val { ($x:expr) => { assert_eq!($x, 1); }; }\n\npub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() { check_val!(super::f()); }\n}\n";
    let head = "#[cfg(test)]\nmacro_rules! check_val { ($x:expr) => { assert_eq!($x, 1); }; }\n\npub fn f() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() { check_val!(super::f()); }\n    #[test]\n    fn b() { assert_eq!(super::f(), 2); }\n}\n";
    let got = analyze(base, head).unwrap();
    let spliced = got.spliced.unwrap();
    let macro_pos = spliced.find("macro_rules! check_val").unwrap();
    let caller_pos = spliced.find("check_val!(super::f())").unwrap();
    assert!(
        macro_pos < caller_pos,
        "macro_rules! must stay above its callers:\n{spliced}"
    );
}

#[test]
fn refuses_new_nested_scope_and_duplicate_scopes_in_base_or_head() {
    let base_no_mod = "pub fn root() {}\n";
    let head_new_mod =
        "pub fn root() {}\nmod fresh {\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n";
    let err = analyze(base_no_mod, head_new_mod).unwrap_err();
    assert!(err.contains("new nested module"), "{err}");

    // Duplicate scopes in base.
    let base_dup = "#[cfg(unix)]\nmod imp {\n    pub fn f() -> u32 { 1 }\n}\n#[cfg(windows)]\nmod imp {\n    pub fn f() -> u32 { 1 }\n}\n";
    let head_dup = "#[cfg(unix)]\nmod imp {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n#[cfg(windows)]\nmod imp {\n    pub fn f() -> u32 { 1 }\n}\n";
    assert!(
        analyze(base_dup, head_dup)
            .unwrap_err()
            .contains("ambiguous duplicate nested module")
    );

    // Astra Round-3 P1 #6: single base module split into duplicate modules in head.
    let base_one = "mod imp {\n    pub fn f() -> u32 { 1 }\n}\n";
    let head_split = "#[cfg(unix)]\nmod imp {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n#[cfg(windows)]\nmod imp {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n";
    assert!(
        analyze(base_one, head_split)
            .unwrap_err()
            .contains("ambiguous duplicate nested module")
    );
}

#[test]
fn external_mod_tests_and_grouped_use_and_default_generic_struct_work_cleanly() {
    let base = "pub fn f() {}\n#[cfg(test)]\nmod tests;\n";
    let head = "pub fn f() {}\n#[cfg(test)]\n#[path = \"other.rs\"]\nmod tests;\n";
    let got = analyze(base, head).unwrap();
    assert!(!got.adds_tests);
    assert!(got.changes_non_test);
    assert!(got.spliced.is_none());

    let base_u = "mod café {\n    pub fn f() -> u32 { 1 }\n}\n";
    let head_u = "mod café {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    use std::collections::{HashMap, HashSet};\n    #[cfg(test)]\n    mod t { #[test] fn k() { assert_eq!(super::f(), 2); } }\n}\n";
    let spliced_u = analyze(base_u, head_u).unwrap().spliced.unwrap();
    assert!(spliced_u.contains("use std::collections::{HashMap, HashSet};"));

    let base_s = "pub struct Boxed<T = u8> { pub inner: T }\n";
    let head_s = "pub struct Boxed<T = u16> { pub inner: T }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn check() { let _ = super::Boxed { inner: 1u16 }; }\n}\n";
    let got_s = analyze(base_s, head_s).unwrap();
    assert!(got_s.adds_tests);
    assert!(got_s.spliced.unwrap().contains("pub struct Boxed<T = u8>"));
}
