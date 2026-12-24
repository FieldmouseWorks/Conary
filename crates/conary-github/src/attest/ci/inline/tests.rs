use super::*;

fn has_inline_tests(src: &str) -> Result<bool, String> {
    scan_added(src).map(|s| s.has_inline_tests)
}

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
fn refuses_inline_test_splicing_when_file_defines_macro_rules() {
    // Textual `macro_rules!` lexical scoping/shadowing cannot be safely
    // preserved across arbitrary inline splices or restorations: fail closed.
    let base = "#[cfg(test)]\nmacro_rules! check_val { ($x:expr) => { assert_eq!($x, 1); }; }\n\npub fn f() -> u32 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() { check_val!(super::f()); }\n}\n";
    let head = "#[cfg(test)]\nmacro_rules! check_val { ($x:expr) => { assert_eq!($x, 1); }; }\n\npub fn f() -> u32 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn a() { check_val!(super::f()); }\n    #[test]\n    fn b() { assert_eq!(super::f(), 2); }\n}\n";
    assert!(analyze(base, head).is_err());

    let base_new_mac =
        "pub fn prod() -> u32 { 1 }\n\n#[test]\nfn existing() { assert_eq!(prod(), 1); }\n";
    let head_new_mac = "pub fn prod() -> u32 { 2 }\n\n#[cfg(test)]\nmacro_rules! check { ($e:expr) => { assert_eq!($e, 2); }; }\n\n#[test]\nfn existing() { check!(prod()); }\n";
    assert!(analyze(base_new_mac, head_new_mac).is_err());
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
    assert!(!got.changes_non_test);
    assert!(
        got.spliced
            .as_deref()
            .unwrap()
            .contains("#[path = \"other.rs\"]")
    );
    assert!(!got.changed_external_mods.is_empty());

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

    // P1-12 (Round 5 & Round 6): file with `#![allow(dead_code)]` and deleted
    // `#[cfg(test)] macro_rules! old` fails closed rather than risking broken
    // lexical restoration.
    let base_inner = "#![allow(dead_code)]\n#[cfg(test)]\nmacro_rules! old { () => {} }\npub fn prod() { #[cfg(test)] old!(); }\n";
    let head_inner = "#![allow(dead_code)]\npub fn prod() {}\n#[test]\nfn added() {}\n";
    assert!(analyze(base_inner, head_inner).is_err());

    // P2-2: valid trailing-comma `cfg(test,)` and `cfg(not(windows,))` are accepted.
    assert!(has_inline_tests("#[cfg(test,)]\nmod t { #[test] fn a() {} }\n").unwrap());
    let base_tc = "#[cfg(not(windows,))]\npub fn prod() -> u32 { 1 }\n";
    let head_tc = "#[cfg(not(windows,))]\npub fn prod() -> u32 { 2 }\n#[cfg(test,)]\n#[test]\nfn added() {}\n";
    let got_tc = analyze(base_tc, head_tc).unwrap();
    assert!(got_tc.changes_non_test && got_tc.adds_tests);
}

#[test]
fn round6_regressions_comment_shebang_shadowed_tool_metavar_macro_cfg_flip_and_bool_cfg() {
    // P1-5: `#! /* ok */ [allow(unused)]` is an inner attribute, NOT a shebang.
    let base_ca = "pub fn prod() -> i32 { 1 }\n";
    let head_ca = "#! /* ok */ [allow(unused)] #[test] fn added() {}\npub fn prod() -> i32 { 2 }\n";
    let got_ca = analyze(base_ca, head_ca).unwrap();
    assert!(got_ca.changes_non_test && got_ca.adds_tests);

    // P1-6a: aliasing `test` to a seed name (`quickcheck`) still fails closed.
    let head_qc = "use core::prelude::v1::test as quickcheck;\npub fn prod() -> i32 { 2 }\n#[quickcheck]\nfn added() {}\n";
    assert!(analyze(base_ca, head_qc).is_err());

    // P1-6b: locally shadowed `mod clippy` re-exporting `test` fails closed.
    let head_mod_clippy = "mod clippy { pub use core::prelude::v1::test; }\npub fn prod() -> i32 { 2 }\n#[clippy::test]\nfn added() {}\n";
    assert!(analyze(base_ca, head_mod_clippy).is_err());

    // P1-7a: metavariable attribute `#[$a]` in `macro_rules!` + `make!(test)` fails closed.
    let base_mv =
        "macro_rules! make { ($a:meta) => { #[$a] fn added() {} }; }\npub fn prod() -> i32 { 1 }\n";
    let head_mv = "macro_rules! make { ($a:meta) => { #[$a] fn added() {} }; }\npub fn prod() -> i32 { 2 }\nmake!(test);\n";
    assert!(analyze(base_mv, head_mv).is_err());

    // P1-8: activating an unchanged `#[cfg_attr(test, test)]` via enclosing or file-level cfg flip fails closed.
    let base_amb_mod = "pub fn prod() -> i32 { 1 }\n#[cfg(windows)]\nmod inner { #[cfg_attr(test, test)] fn added() {} }\n";
    let head_amb_mod = "pub fn prod() -> i32 { 2 }\n#[cfg(unix)]\nmod inner { #[cfg_attr(test, test)] fn added() {} }\n";
    assert!(analyze(base_amb_mod, head_amb_mod).is_err());

    let base_amb_file =
        "#![cfg(windows)]\npub fn prod() -> i32 { 1 }\n#[cfg_attr(test, test)]\nfn added() {}\n";
    let head_amb_file =
        "#![cfg(unix)]\npub fn prod() -> i32 { 2 }\n#[cfg_attr(test, test)]\nfn added() {}\n";
    assert!(analyze(base_amb_file, head_amb_file).is_err());

    // P1-9: inserting `#[test]` between two production `macro_rules! v` fails closed.
    let base_v = "macro_rules! v { () => { 1 } }\nmacro_rules! v { () => { 2 } }\npub fn prod() -> i32 { 1 }\n";
    let head_v = "macro_rules! v { () => { 1 } }\n#[test]\nfn added() { assert_eq!(v!(), 1); }\nmacro_rules! v { () => { 2 } }\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_v, head_v).is_err());

    // P1-10: top-level helper/mod cfg change or prod->test conversion fails closed.
    let base_h = "#[cfg(test)]\nfn helper() {}\npub fn prod() { #[cfg(test)] helper(); }\n";
    let head_h =
        "#[cfg(all(test, windows))]\nfn helper() {}\npub fn prod() {}\n#[test]\nfn added() {}\n";
    assert!(analyze(base_h, head_h).is_err());

    let base_conv = "fn helper() {}\npub fn prod() -> i32 { 1 }\n";
    let head_conv =
        "#[cfg(test)]\nfn helper() {}\npub fn prod() -> i32 { 2 }\n#[test]\nfn added() {}\n";
    assert!(analyze(base_conv, head_conv).is_err());

    // P1-11: deleted `macro_rules! m` inside retained `#[cfg(test)] mod t` fails closed.
    let base_rm_mac = "#[cfg(test)]\nmod t { macro_rules! m { () => { 1 } } pub fn f() -> i32 { m!() } }\npub fn prod() -> i32 { 1 }\n";
    let head_rm_mac = "macro_rules! m { () => { 1 } }\n#[cfg(test)]\nmod t { pub fn f() -> i32 { m!() } #[test] fn added() {} }\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_rm_mac, head_rm_mac).is_err());

    // P2-13: boolean `cfg(true)`, `cfg(all(test, true))`, `cfg_attr(true, test)` work cleanly.
    assert!(has_inline_tests("#[cfg(all(test, true))]\nfn t() {}\n").unwrap());
    assert!(has_inline_tests("#[cfg_attr(true, test)]\nfn t() {}\n").unwrap());
    let base_bool = "#[cfg(true)]\npub fn prod() -> i32 { 1 }\n";
    let head_bool = "#[cfg(true)]\npub fn prod() -> i32 { 2 }\n#[cfg(all(test, true))]\n#[cfg_attr(true, test)]\nfn added() { assert_eq!(prod(), 2); }\n";
    let got_bool = analyze(base_bool, head_bool).unwrap();
    assert!(got_bool.changes_non_test && got_bool.adds_tests);
}

#[test]
fn round7_regressions_bidi_shebang_indirect_macro_macro_use_and_namespace_collision() {
    // P1-3: Rust `Pattern_White_Space` (`U+200E`) between `#!` and `[` is an
    // inner attribute, NOT a shebang.
    let base_bidi = "pub fn prod() -> i32 { 1 }\n";
    let head_bidi = "#!\u{200E}[allow(unused)] #[test] fn added() {}\npub fn prod() -> i32 { 2 }\n";
    let got_bidi = analyze(base_bidi, head_bidi).unwrap();
    assert!(got_bidi.changes_non_test && got_bidi.adds_tests);

    // P1-5a: indirect `macro_rules! make { () => { make!(test); }; ... }` + `make!();` fails closed.
    let base_ind = "macro_rules! make { () => { make!(test); }; ($a:meta) => { #[$a] fn added() {} }; }\npub fn prod() -> i32 { 1 }\n";
    let head_ind = "macro_rules! make { () => { make!(test); }; ($a:meta) => { #[$a] fn added() {} }; }\npub fn prod() -> i32 { 2 }\nmake!();\n";
    assert!(analyze(base_ind, head_ind).is_err());

    // P1-7: external `#[macro_use]` imports with inline test splicing fail closed.
    let base_mu = "#[macro_use]\nmod a;\n#[macro_use]\nmod b;\npub fn prod() -> i32 { 1 }\n";
    let head_mu = "#[macro_use]\nmod a;\n#[test]\nfn added() { assert_eq!(v!(), 1); }\n#[macro_use]\nmod b;\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_mu, head_mu).is_err());

    // P1-8: cross-kind Rust Value-namespace collision (`const added` vs `#[test] fn added`) fails closed.
    let base_ns = "const added: i32 = 0;\npub fn prod() -> i32 { 1 }\n";
    let head_ns = "#[test]\nfn added() {}\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_ns, head_ns).is_err());
}

#[test]
fn round8_regressions_lexical_macros_include_cfg_macro_use_imports_unicode_and_anon_const() {
    // P1-3a: invocation BEFORE a later local `macro_rules! make` keeps `"make"`
    // in `item_macros` so RepoScan checks imported generators.
    let base_lex = "pub fn prod() -> i32 { 1 }\n";
    let head_lex = "make!(added);\nmacro_rules! make { () => {}; }\npub fn prod() -> i32 { 2 }\n";
    let got_lex = analyze(base_lex, head_lex).unwrap();
    assert!(got_lex.item_macros.contains("make"));

    // P1-3b: local wrapper `wrap!() => make!(added)` propagates unresolved
    // callee `"make"` into `item_macros`.
    let head_wrap =
        "macro_rules! wrap { () => { make!(added); }; }\nwrap!();\npub fn prod() -> i32 { 2 }\n";
    let got_wrap = analyze(base_lex, head_wrap).unwrap();
    assert!(got_wrap.item_macros.contains("make"));

    // P1-6: added, cfg-activated, or aliased item-level `include!(...)` fails closed.
    let head_inc = "pub fn prod() -> i32 { 2 }\ninclude!(\"cases.rs\");\n";
    assert!(analyze(base_lex, head_inc).is_err());
    let base_inc_cfg =
        "#[cfg(windows)]\nmod inner { include!(\"cases.rs\"); }\npub fn prod() -> i32 { 1 }\n";
    let head_inc_cfg =
        "#[cfg(unix)]\nmod inner { include!(\"cases.rs\"); }\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_inc_cfg, head_inc_cfg).is_err());
    let head_inc_alias =
        "use core::include as pull;\npub fn prod() -> i32 { 2 }\npull!(\"cases.rs\");\n";
    assert!(analyze(base_lex, head_inc_alias).is_err());

    // P1-7: conditional `#[cfg_attr(test, macro_use)]` blocks inline splicing.
    let base_cmu = "#[cfg_attr(test, macro_use)]\nmod a;\n#[cfg_attr(test, macro_use)]\nmod b;\npub fn prod() -> i32 { 1 }\n";
    let head_cmu = "#[cfg_attr(test, macro_use)]\nmod a;\n#[test]\nfn added() { check!(); }\n#[cfg_attr(test, macro_use)]\nmod b;\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_cmu, head_cmu).is_err());

    // P1-8a: imported binding `use other::added;` colliding with `#[test] fn added()` fails closed.
    let base_use = "use other::added;\npub fn prod() -> i32 { 1 }\n";
    let head_use = "#[test]\nfn added() {}\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_use, head_use).is_err());

    // P1-8b: glob import `use other::*;` in a spliced scope fails closed.
    let base_glob = "use other::*;\npub fn prod() -> i32 { 1 }\n";
    let head_glob = "use other::*;\n#[test]\nfn added() {}\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_glob, head_glob).is_err());

    // P1-8c: NFC/NFD Unicode collision (`fn café()` vs `#[test] fn cafe\u{301}()`) fails closed.
    let base_nfc = "fn caf\u{00e9}() {}\npub fn prod() -> i32 { 1 }\n";
    let head_nfd = "#[test]\nfn cafe\u{0301}() {}\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_nfc, head_nfd).is_err());

    // P2-9: anonymous `const _: () = ();` produces NO false collision alongside
    // production `const _: () = ();` or inside a `#[cfg(test)] mod`.
    let base_anon = "const _: () = ();\npub fn prod() -> i32 { 1 }\n";
    let head_anon = "const _: () = ();\n#[cfg(test)]\nconst _: () = ();\n#[test]\nfn added() { assert_eq!(prod(), 2); }\npub fn prod() -> i32 { 2 }\n";
    let got_anon = analyze(base_anon, head_anon).unwrap();
    assert!(got_anon.changes_non_test && got_anon.adds_tests && got_anon.spliced.is_some());

    let base_anon_mod =
        "pub fn prod() -> i32 { 1 }\n#[cfg(test)]\nmod t {\n    const _: () = ();\n}\n";
    let head_anon_mod = "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod t {\n    const _: () = ();\n    const _: () = ();\n    #[test]\n    fn added() {}\n}\n";
    let got_anon_mod = analyze(base_anon_mod, head_anon_mod).unwrap();
    assert!(
        got_anon_mod.changes_non_test && got_anon_mod.adds_tests && got_anon_mod.spliced.is_some()
    );
}

#[test]
fn round9_regressions_cfg_macro_shadow_wrapper_include_test_use_and_nfc_import() {
    let base = "pub fn prod() -> i32 { 1 }\n";

    // P1-3a: local wrapper calling `make!` BEFORE a later local `macro_rules! make`
    // must still forward `"make"` to `item_macros`.
    let head_wrap_before = "macro_rules! wrap { () => { make!(added); }; }\nwrap!();\nmacro_rules! make { () => {}; }\npub fn prod() -> i32 { 2 }\n";
    let got_wb = analyze(base, head_wrap_before).unwrap();
    assert!(got_wb.item_macros.contains("make"));

    // P1-3b: `#[cfg(any())] macro_rules! make` must NOT shadow an imported `make!`.
    let head_cfg_mac = "#[cfg(any())]\nmacro_rules! make { () => {}; }\nmake!(added);\npub fn prod() -> i32 { 2 }\n";
    let got_cm = analyze(base, head_cfg_mac).unwrap();
    assert!(got_cm.item_macros.contains("make"));

    // P1-4b: local wrapper expanding to `include!("cases.rs")` fails closed.
    let head_wrap_inc = "macro_rules! wrap { () => { include!(\"cases.rs\"); }; }\nwrap!();\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base, head_wrap_inc).is_err());

    // P1-7a: `#[cfg(test)] use other::helper;` colliding with base `fn helper()` fails closed.
    let base_helper = "fn helper() {}\npub fn prod() -> i32 { 1 }\n";
    let head_use_col =
        "#[cfg(test)]\nuse other::helper;\n#[test]\nfn added() {}\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_helper, head_use_col).is_err());

    // P1-7b: imported NFC `use other::café;` colliding with NFD `#[test] fn cafe\u{301}()` fails closed.
    let base_nfc_use = "use other::caf\u{00e9};\npub fn prod() -> i32 { 1 }\n";
    let head_nfd_test =
        "use other::caf\u{00e9};\n#[test]\nfn cafe\u{0301}() {}\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base_nfc_use, head_nfd_test).is_err());

    // P2: newly added `#[cfg(test)] mod tests;` is spliced onto `base`.
    let head_ext_mod = "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod tests;\n";
    let got_ext = analyze(base, head_ext_mod).unwrap();
    assert!(got_ext.changes_non_test);
    let spliced = got_ext
        .spliced
        .expect("adding #[cfg(test)] mod tests; must produce a spliced negative file");
    assert!(spliced.contains("pub fn prod() -> i32 { 1 }"));
    assert!(spliced.contains("mod tests;"));
}

#[test]
fn round10_regressions_external_mod_scan_macro_dispatch_use_self_and_extern_crate_rename() {
    let base = "pub fn prod() -> i32 { 1 }\n";

    // P1-2: newly added `#[cfg(test)] mod helpers;` before `#[test] fn added()`
    // must NOT stop `diff_test_items` before seeing `added`.
    let head_ext_then_test =
        "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod helpers;\n#[test]\nfn added() {}\n";
    let got_et = analyze(base, head_ext_then_test).unwrap();
    assert!(got_et.changes_non_test && got_et.adds_tests);

    // P1-4a: metavariable macro dispatch `macro_rules! wrap { ($m:ident) => { $m!("cases.rs"); } }`
    // + `wrap!(include);` fails closed.
    let head_dispatch = "macro_rules! wrap { ($m:ident) => { $m!(\"cases.rs\"); }; }\nwrap!(include);\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base, head_dispatch).is_err());

    // P1-4b: macro emitting external `mod cases;` fails closed.
    let head_mod_mac =
        "macro_rules! load { () => { mod cases; }; }\nload!();\npub fn prod() -> i32 { 2 }\n";
    assert!(analyze(base, head_mod_mac).is_err());

    // P1-6b: base `use types::case::{self};` colliding with `#[cfg(test)] mod case` fails closed.
    let base_self_use = "use types::case::{self};\npub fn prod() -> i32 { 1 }\n";
    let head_self_col =
        "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod case { #[test] fn a() {} }\n";
    assert!(analyze(base_self_use, head_self_col).is_err());

    // P1-6c: base `extern crate core as helper;` colliding with `#[cfg(test)] mod helper` fails closed.
    let base_ec = "extern crate core as helper;\npub fn prod() -> i32 { 1 }\n";
    let head_ec_col =
        "pub fn prod() -> i32 { 2 }\n#[cfg(test)]\nmod helper { #[test] fn a() {} }\n";
    assert!(analyze(base_ec, head_ec_col).is_err());
}
