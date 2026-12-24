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
fn detects_spaced_raw_unicode_bom_aliased_and_nested_tests() {
    assert!(has_inline_tests("# [test]\nfn spaced() {}\n").unwrap());
    assert!(has_inline_tests("#[r#test]\nfn raw_attr() {}\n").unwrap());
    assert!(has_inline_tests("mod café {\n    #[test]\n    fn u() {}\n}\n").unwrap());
    assert!(has_inline_tests("mod cafe\u{301} {\n    #[test]\n    fn u() {}\n}\n").unwrap());
    // Astra Round-4 P1 #7: U+00B7 middle dot, UTF-8 BOM, and aliased `use ...::test as check`.
    assert!(has_inline_tests("mod a\u{00b7}b {\n    #[test]\n    fn u() {}\n}\n").unwrap());
    assert!(has_inline_tests("\u{feff}#[test]\nfn bom_test() {}\n").unwrap());
    assert!(
        has_inline_tests("use core::prelude::v1::test as check;\n#[check]\nfn aliased() {}\n")
            .is_err()
    );
    assert!(has_inline_tests("#[cfg_attr(test, test)]\nfn ca() {}\n").unwrap());
    assert!(has_inline_tests("#[cfg_attr(all(), test)]\nfn always() {}\n").unwrap());
    // Nested `#[test]` inside a production function fails closed.
    assert!(
        has_inline_tests("pub fn prod() -> u32 {\n    #[test]\n    fn sneaky() {}\n    2\n}\n")
            .is_err()
    );
}

#[test]
fn cfg_attr_preserves_production_code_and_refuses_conditional_mixed_test_attrs() {
    // Astra Round-2 P1 #6, Round-3 P1 #4 & Round-4 P1 #6:
    // `#[cfg_attr(test, allow(...))]`, `#[cfg_attr(test, cfg(test))]`, and
    // `#[cfg_attr(not(all()), test)]` leave their function compiled in
    // production, so editing them MUST mark `changes_non_test`.
    for attr in [
        "#[cfg_attr(test, allow(dead_code))]",
        "#[cfg_attr(test, cfg(test))]",
        "#[cfg_attr(not(all()), test)]",
    ] {
        let base = format!("{attr}\npub fn prod() -> u32 {{ 1 }}\n");
        let head = format!(
            "{attr}\npub fn prod() -> u32 {{ 2 }}\n\n#[test]\nfn added() {{ assert_eq!(prod(), 2); }}\n"
        );
        let got = analyze(&base, &head).unwrap();
        assert!(got.adds_tests, "{attr}");
        assert!(got.changes_non_test, "{attr} must keep prod change visible");
        let spliced = got.spliced.unwrap();
        assert!(spliced.contains("pub fn prod() -> u32 { 1 }"), "{attr}");
        assert!(!spliced.contains("pub fn prod() -> u32 { 2 }"), "{attr}");
    }

    // Astra Round-4 P1 #6: `#[cfg_attr(windows, test)] pub fn prod() -> u32 { 2 }`
    // mixes production and test semantics and MUST fail closed (never return tree: null).
    let base_win = "#[cfg_attr(windows, test)]\npub fn prod() -> u32 { 1 }\n";
    let head_win = "#[cfg_attr(windows, test)]\npub fn prod() -> u32 { 2 }\n#[test]\nfn added() { assert_eq!(prod(), 2); }\n";
    assert!(
        analyze(base_win, head_win).is_err(),
        "conditional #[cfg_attr(windows, test)] edit must fail closed"
    );

    // Astra Round-4 P1 #7 in `analyze`: aliased `test`, BOM, and U+00B7 module.
    let base_alias = "pub fn prod() -> u32 { 1 }\n";
    let head_alias = "use core::prelude::v1::test as check;\npub fn prod() -> u32 { 2 }\n#[check]\nfn added() {}\n";
    assert!(analyze(base_alias, head_alias).is_err());

    let base_bom = "\u{feff}pub fn prod() -> u32 { 1 }\n";
    let head_bom =
        "\u{feff}#[test]\nfn added() { assert_eq!(prod(), 2); }\npub fn prod() -> u32 { 2 }\n";
    let got_bom = analyze(base_bom, head_bom).unwrap();
    assert!(got_bom.adds_tests && got_bom.changes_non_test);

    let base_dot = "mod a\u{00b7}b {\n    pub fn prod() -> u32 { 1 }\n}\n";
    let head_dot = "mod a\u{00b7}b {\n    pub fn prod() -> u32 { 2 }\n    #[test]\n    fn added() { assert_eq!(prod(), 2); }\n}\n";
    let got_dot = analyze(base_dot, head_dot).unwrap();
    assert!(got_dot.adds_tests && got_dot.changes_non_test);
    assert!(got_dot.spliced.unwrap().contains("fn added()"));
}

#[test]
fn adding_test_at_eof_or_between_unchanged_items_is_tests_only() {
    // Astra Round-3 P2: blank line before added test at EOF.
    let base = "pub fn f() -> u32 { 1 }\n";
    let head = "pub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert_eq!(super::f(), 1); }\n}\n";
    let got = analyze(base, head).unwrap();
    assert!(got.adds_tests);
    assert!(!got.changes_non_test);

    // Astra Round-4 P2 #10: inserting a test between two unchanged production items.
    let base_mid = "pub fn a() -> u32 { 1 }\n\npub fn b() -> u32 { 2 }\n";
    let head_mid = "pub fn a() -> u32 { 1 }\n\n#[test]\nfn t() { assert_eq!(a() + b(), 3); }\n\npub fn b() -> u32 { 2 }\n";
    let got_mid = analyze(base_mid, head_mid).unwrap();
    assert!(got_mid.adds_tests);
    assert!(
        !got_mid.changes_non_test,
        "inserting test between unchanged functions must remain tests-only"
    );
}

#[test]
fn pure_inner_test_deletion_is_not_classified_as_test_addition() {
    // Astra Round-4 P2 #11: removing one of two tests inside an otherwise
    // unchanged `#[cfg(test)] mod tests` alongside a prod change qualifies for
    // the deletion-only exemption (`adds_tests == false`).
    let base = "pub fn prod() -> u32 { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn keep() {}\n    #[test]\n    fn drop_me() {}\n}\n";
    let head =
        "pub fn prod() -> u32 { 2 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn keep() {}\n}\n";
    let got = analyze(base, head).unwrap();
    assert!(got.changes_non_test);
    assert!(
        !got.adds_tests,
        "pure deletion of an inner test must not set adds_tests"
    );
}

#[test]
fn partial_helper_deletion_top_level_single_and_deeply_nested_emits_control_trees() {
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

    // Single-level helper deleted INSIDE a retained `#[cfg(test)] mod fixtures`.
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

    // Astra Round-4 P1 #8: deeply nested helper deletion (`fixtures::inner::helper`)
    // when `prod()` calls `#[cfg(test)] fixtures::inner::helper()`.
    let base_deep = "pub fn prod() -> u32 {\n    #[cfg(test)] fixtures::inner::helper();\n    1\n}\n#[cfg(test)]\nmod fixtures {\n    pub mod inner {\n        pub fn helper() {}\n    }\n}\n";
    let head_deep = "pub fn prod() -> u32 {\n    2\n}\n#[cfg(test)]\nmod fixtures {\n    pub mod inner {}\n    #[test]\n    fn added() {}\n}\n";
    let got_deep = analyze(base_deep, head_deep).unwrap();
    assert!(got_deep.adds_tests && got_deep.changes_non_test);
    let deep_removed = got_deep
        .removed_control
        .expect("deeply nested helper removal must emit removed_control");
    assert!(deep_removed.contains("fixtures::inner::helper();"));
    assert!(!deep_removed.contains("pub fn helper()"));
    let deep_restored = got_deep.restored_tree.expect("must emit restored_tree");
    assert!(deep_restored.contains("pub fn helper()"));
    assert!(deep_restored.contains("fn added()"));
}

#[test]
fn existing_and_newly_added_macro_rules_stay_above_their_callers() {
    // Astra Round-3 P1 #7: unchanged `#[cfg(test)] macro_rules!` stays above callers.
    let base = "#[cfg(test)]\nmacro_rules! check_val { ($x:expr) => { assert_eq!($x, 1); }; }\n\npub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() { check_val!(super::f()); }\n}\n";
    let head = "#[cfg(test)]\nmacro_rules! check_val { ($x:expr) => { assert_eq!($x, 1); }; }\n\npub fn f() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() { check_val!(super::f()); }\n    #[test]\n    fn b() { assert_eq!(super::f(), 2); }\n}\n";
    let got = analyze(base, head).unwrap();
    let spliced = got.spliced.unwrap();
    assert!(
        spliced.find("macro_rules! check_val").unwrap()
            < spliced.find("check_val!(super::f())").unwrap()
    );

    // Astra Round-4 P1 #9: NEW `#[cfg(test)] macro_rules! check` added BEFORE
    // an edited existing test MUST stay before that test in `spliced`.
    let base_new_mac =
        "pub fn prod() -> u32 { 1 }\n\n#[test]\nfn existing() { assert_eq!(prod(), 1); }\n";
    let head_new_mac = "pub fn prod() -> u32 { 2 }\n\n#[cfg(test)]\nmacro_rules! check { ($e:expr) => { assert_eq!($e, 2); }; }\n\n#[test]\nfn existing() { check!(prod()); }\n";
    let got_new = analyze(base_new_mac, head_new_mac).unwrap();
    let spliced_new = got_new.spliced.unwrap();
    assert!(
        spliced_new.find("macro_rules! check").unwrap()
            < spliced_new.find("check!(prod())").unwrap(),
        "new macro_rules! must precede its caller:\n{spliced_new}"
    );
}

#[test]
fn refuses_new_nested_duplicate_cfg_changed_and_raw_duplicate_scopes() {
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

    // Single base module split into duplicate modules in head (including `mod imp` + `mod r#imp`).
    let base_one = "mod imp {\n    pub fn f() -> u32 { 1 }\n}\n";
    let head_split = "#[cfg(unix)]\nmod imp {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n#[cfg(windows)]\nmod r#imp {\n    pub fn f() -> u32 { 2 }\n    #[cfg(test)]\n    mod t { #[test] fn k() {} }\n}\n";
    assert!(
        analyze(base_one, head_split)
            .unwrap_err()
            .contains("ambiguous duplicate nested module")
    );

    // Astra Round-4 P1 #9: enclosing non-test module changes `#[cfg]` attributes.
    let base_cfg = "mod imp {\n    pub fn f() -> u32 { 1 }\n}\n";
    let head_cfg = "#[cfg(windows)]\nmod imp {\n    pub fn f() -> u32 { 2 }\n    #[test]\n    fn t() { assert_eq!(f(), 2); }\n}\n";
    assert!(
        analyze(base_cfg, head_cfg)
            .unwrap_err()
            .contains("changed its #[cfg]/#[cfg_attr]")
    );

    // Astra Round-4 P1 #8: duplicate `#[cfg(all(test, unix))]` + `#[cfg(all(test, windows))]` test modules.
    let base_dup_test = "pub fn f() -> u32 { 1 }\n#[cfg(all(test, unix))]\nmod tests { #[test] fn a() {} }\n#[cfg(all(test, windows))]\nmod tests { #[test] fn b() {} }\n";
    let head_dup_test = "pub fn f() -> u32 { 2 }\n#[cfg(all(test, unix))]\nmod tests { #[test] fn a() {} #[test] fn c() {} }\n#[cfg(all(test, windows))]\nmod tests { #[test] fn b() {} }\n";
    assert!(
        analyze(base_dup_test, head_dup_test)
            .unwrap_err()
            .contains("ambiguous duplicate inline test")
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

#[test]
fn round5_regressions_tool_attrs_transitive_aliases_macros_shebang_cfg_and_restoration() {
    // P1-5: `#[clippy::test]` is an inert tool attribute, never test-only.
    let base_clippy = "#[clippy::test]\npub fn prod() -> u32 { 1 }\n";
    let head_clippy = "#[clippy::test]\npub fn prod() -> u32 { 2 }\n#[test]\nfn added() {}\n";
    let got_clippy = analyze(base_clippy, head_clippy).unwrap();
    assert!(got_clippy.changes_non_test && got_clippy.adds_tests);
    assert!(
        got_clippy
            .spliced
            .unwrap()
            .contains("pub fn prod() -> u32 { 1 }")
    );

    // Ambiguous qualified `#[p::test]` fails closed.
    let head_qual =
        "use core::prelude::v1 as p;\npub fn prod() -> u32 { 2 }\n#[p::test]\nfn added() {}\n";
    assert!(analyze("pub fn prod() -> u32 { 1 }\n", head_qual).is_err());

    // P1-6: transitive alias chain `test -> first -> second` fails closed.
    let head_trans = "use core::prelude::v1::test as first;\nuse first as second;\npub fn prod() -> u32 { 2 }\n#[second]\nfn added() {}\n";
    assert!(analyze("pub fn prod() -> u32 { 1 }\n", head_trans).is_err());
    assert!(has_inline_tests(head_trans).is_err());

    // P1-7: unchanged non-test `macro_rules!` generating `#[test]` + new invocation fails closed.
    let base_mac =
        "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\npub fn prod() -> u32 { 1 }\n";
    let head_mac = "macro_rules! make { ($n:ident) => { #[test] fn $n() {} }; }\npub fn prod() -> u32 { 2 }\nmake!(added);\n";
    assert!(analyze(base_mac, head_mac).is_err());

    // P1-8: shebang line is stripped before `syn::parse_file` and preserved in spliced output.
    let base_sb = "#!/usr/bin/env rust-script\npub fn prod() -> u32 { 1 }\n";
    let head_sb =
        "#!/usr/bin/env rust-script\npub fn prod() -> u32 { 2 }\n#[test]\nfn added() {}\n";
    let got_sb = analyze(base_sb, head_sb).unwrap();
    assert!(got_sb.changes_non_test && got_sb.adds_tests);
    let spliced_sb = got_sb.spliced.unwrap();
    assert!(spliced_sb.starts_with("#!/usr/bin/env rust-script\n"));
    assert!(spliced_sb.contains("pub fn prod() -> u32 { 1 }"));
    assert!(spliced_sb.contains("fn added()"));

    // P1-9: enclosing `#[cfg(windows)]` -> `#[cfg(unix)]` with unchanged test fails closed,
    // AND adding file-level `#![cfg(windows)]` fails closed.
    let base_flip =
        "pub fn prod() -> u32 { 1 }\n#[cfg(windows)]\nmod imp { #[test] fn added() {} }\n";
    let head_flip = "pub fn prod() -> u32 { 2 }\n#[cfg(unix)]\nmod imp { #[test] fn added() {} }\n";
    assert!(analyze(base_flip, head_flip).is_err());

    let base_fcfg = "pub fn prod() -> u32 { 1 }\n";
    let head_fcfg =
        "#![cfg(windows)]\npub fn prod() -> u32 { 2 }\n#[test]\nfn added() { panic!() }\n";
    assert!(analyze(base_fcfg, head_fcfg).is_err());

    // P1-10: cross-scope `#[cfg(test)] macro_rules!` shadowing production macro above `mod imp` fails closed.
    let base_cross = "macro_rules! val { () => { 1 } }\nmod imp { pub fn prod() -> u32 { 1 } }\n";
    let head_cross = "macro_rules! val { () => { 1 } }\n#[cfg(test)]\nmacro_rules! val { () => { 2 } }\nmod imp { pub fn prod() -> u32 { 2 } #[test] fn added() { assert_eq!(val!(), 2); } }\n";
    assert!(analyze(base_cross, head_cross).is_err());

    // P1-11: duplicate conditional helpers inside retained `#[cfg(test)] mod` fail closed.
    let base_dup_h = "pub fn prod() { #[cfg(test)] fixtures::helper(); }\n#[test]\nfn old() { prod(); }\n#[cfg(test)]\nmod fixtures {\n    #[cfg(unix)] pub fn helper() {}\n    #[cfg(windows)] pub fn helper() {}\n}\n";
    let head_dup_h = "pub fn prod() {}\n#[test]\nfn old() { prod(); }\n#[cfg(test)]\nmod fixtures {\n    #[cfg(windows)] pub fn helper() {}\n    #[test] fn added() {}\n}\n";
    assert!(analyze(base_dup_h, head_dup_h).is_err());

    // P1-12: restoring a deleted `macro_rules!` in a file with `#![allow(dead_code)]`
    // places the macro AFTER `#![allow(dead_code)]` and stays syntactically valid.
    let base_inner = "#![allow(dead_code)]\n#[cfg(test)]\nmacro_rules! old { () => {} }\npub fn prod() { #[cfg(test)] old!(); }\n";
    let head_inner = "#![allow(dead_code)]\npub fn prod() {}\n#[test]\nfn added() {}\n";
    let got_inner = analyze(base_inner, head_inner).unwrap();
    let restored = got_inner.restored_tree.expect("must emit restored_tree");
    assert!(
        restored.find("#![allow(dead_code)]").unwrap() < restored.find("macro_rules! old").unwrap(),
        "restored macro must come after file-level inner attributes:\n{restored}"
    );
    syn::parse_file(&restored).expect("restored tree must parse cleanly");

    // P2-2: valid trailing-comma `cfg(test,)` and `cfg(not(windows,))` are accepted.
    assert!(has_inline_tests("#[cfg(test,)]\nmod t { #[test] fn a() {} }\n").unwrap());
    let base_tc = "#[cfg(not(windows,))]\npub fn prod() -> u32 { 1 }\n";
    let head_tc = "#[cfg(not(windows,))]\npub fn prod() -> u32 { 2 }\n#[cfg(test,)]\n#[test]\nfn added() {}\n";
    let got_tc = analyze(base_tc, head_tc).unwrap();
    assert!(got_tc.changes_non_test && got_tc.adds_tests);
}
