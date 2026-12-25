use syn::punctuated::Punctuated;
use syn::{Attribute, Expr, Item, Lit, Meta, Token};

use super::{Run, Site, TestRef, TestSite};

const GATES: [&str; 3] = ["cfg", "cfg_attr", "ignore"];

// #8510: B1, a cfg holds in the full QA only when it is true with `test` set and every test-shard feature off.
fn qa_value(meta: &Meta) -> Option<bool> {
    let list = match meta {
        Meta::Path(path) => return path.is_ident("test").then_some(true),
        Meta::NameValue(pair) => {
            let shard = matches!(&pair.value, Expr::Lit(lit)
                if matches!(&lit.lit, Lit::Str(name) if name.value().starts_with("test-shard-")));
            return (pair.path.is_ident("feature") && shard).then_some(false);
        }
        Meta::List(list) => list,
    };
    let parts: Vec<Option<bool>> = list
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?
        .iter()
        .map(qa_value)
        .collect();
    let settle = |unit: bool| {
        if parts.contains(&Some(!unit)) {
            Some(!unit)
        } else {
            parts.iter().all(|part| *part == Some(unit)).then_some(unit)
        }
    };
    match list.path.get_ident()?.to_string().as_str() {
        "all" => settle(true),
        "any" => settle(false),
        "not" => match parts.as_slice() {
            [one] => one.map(|value| !value),
            _ => None,
        },
        _ => None,
    }
}

fn shown(name: &str, attribute: &Attribute) -> String {
    match &attribute.meta {
        Meta::List(list) => {
            let tokens = list.tokens.to_string();
            format!(
                "#[{name}({})]",
                tokens.replace(" ,", ",").replace(" (", "(")
            )
        }
        _ => format!("#[{name}]"),
    }
}

fn judge<'a>(attributes: impl IntoIterator<Item = &'a Attribute>) -> Run {
    let mut ignored = None;
    for attribute in attributes {
        let path = attribute.path();
        if path.is_ident("cfg") {
            let holds = attribute
                .parse_args::<Meta>()
                .ok()
                .as_ref()
                .and_then(qa_value);
            if holds != Some(true) {
                return Run::Unjudged(shown("cfg", attribute));
            }
        } else if path.is_ident("cfg_attr") {
            let parts = attribute
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .ok();
            let gating = parts.as_ref().is_none_or(|parts| {
                let named = |meta: &Meta| GATES.iter().any(|name| meta.path().is_ident(name));
                parts.iter().skip(1).any(named)
            });
            let holds = parts
                .as_ref()
                .and_then(|parts| parts.first())
                .and_then(qa_value);
            if gating && holds != Some(false) {
                return Run::Unjudged(shown("cfg_attr", attribute));
            }
        } else if path.is_ident("ignore") {
            ignored = Some(match &attribute.meta {
                Meta::Path(_) => String::new(),
                Meta::NameValue(pair) => match &pair.value {
                    Expr::Lit(lit) => match &lit.lit {
                        Lit::Str(reason) => reason.value(),
                        _ => return Run::Unjudged(shown("ignore", attribute)),
                    },
                    _ => return Run::Unjudged(shown("ignore", attribute)),
                },
                Meta::List(_) => return Run::Unjudged(shown("ignore", attribute)),
            });
        }
    }
    ignored.map_or(Run::Runs, Run::Ignored)
}

fn walk<'a>(
    items: &'a [Item],
    module: &mut Vec<String>,
    outer: &mut Vec<&'a Attribute>,
    visit: &mut impl FnMut(&'a Item, &[String], &[&'a Attribute]),
) {
    for item in items {
        visit(item, module, outer);
        if let Item::Mod(found) = item
            && let Some((_, inner)) = &found.content
        {
            let depth = outer.len();
            module.push(found.ident.to_string());
            outer.extend(&found.attrs);
            walk(inner, module, outer, visit);
            module.pop();
            outer.truncate(depth);
        }
    }
}

fn walk_file<'a>(
    file: &'a syn::File,
    visit: &mut impl FnMut(&'a Item, &[String], &[&'a Attribute]),
) {
    walk(
        &file.items,
        &mut Vec::new(),
        &mut file.attrs.iter().collect(),
        visit,
    );
}

/// # Errors
/// The source is not Rust that parses.
pub fn test_sites(source: &str, test: &TestRef) -> Result<Vec<TestSite>, String> {
    let file = syn::parse_file(source).map_err(|error| error.to_string())?;
    let function = test.function();
    let mut sites = Vec::new();
    walk_file(&file, &mut |item, module, outer| {
        let Item::Fn(found) = item else {
            return;
        };
        let tested = found.attrs.iter().any(|attribute| {
            let last = attribute.path().segments.last();
            last.is_some_and(|segment| segment.ident == "test")
        });
        let path: Vec<&str> = module
            .iter()
            .map(String::as_str)
            .chain([function])
            .collect();
        let path = path.join("::");
        if found.sig.ident == function
            && tested
            && (test.name == path || test.name.ends_with(&format!("::{path}")))
        {
            let run = judge(outer.iter().copied().chain(&found.attrs));
            sites.push(TestSite {
                module: module.to_vec(),
                run,
            });
        }
    });
    Ok(sites)
}

#[must_use]
pub fn mount_run(source: &str, line: usize) -> Run {
    let Ok(file) = syn::parse_file(source) else {
        return Run::Unjudged("a mounting file that does not parse".into());
    };
    let mut runs = Vec::new();
    walk_file(&file, &mut |item, _, outer| {
        let (attributes, at) = match item {
            Item::Mod(found) if found.content.is_none() => {
                (&found.attrs, found.mod_token.span.start().line)
            }
            Item::Macro(found) if found.mac.path.is_ident("include") => {
                (&found.attrs, found.mac.bang_token.spans[0].start().line)
            }
            _ => return,
        };
        if at == line {
            runs.push(judge(outer.iter().copied().chain(attributes)));
        }
    });
    let fallback = Run::Unjudged(format!("a mount at line {line} the reader cannot find"));
    let first = runs.first().cloned().unwrap_or(fallback);
    runs.into_iter()
        .find(|run| *run != Run::Runs)
        .unwrap_or(first)
}

#[must_use]
pub fn site(source: Option<&str>, test: &TestRef) -> Site {
    let Some(source) = source else {
        return Site::Absent;
    };
    let read = match test_sites(source, test).as_deref() {
        Ok([]) => Site::Absent,
        Ok([one]) => match one.run {
            Run::Runs => Site::Runnable,
            Run::Ignored(_) => Site::Ignored,
            Run::Unjudged(_) => Site::Unreadable,
        },
        _ => Site::Unreadable,
    };
    // #8510: the daemon reads on every pass, and each parse would stay in this thread's span map.
    proc_macro2::extra::invalidate_current_thread_spans();
    read
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn test(name: &str) -> TestRef {
        TestRef {
            package: "demo".into(),
            file: "crates/demo/src/a.rs".into(),
            name: format!("a::{name}"),
        }
    }

    #[test]
    fn the_site_reader_finds_a_test_and_its_ignore_reason_8510() {
        let source = r#"
#[cfg(test)]
mod tests {
    #[test]
    fn plain() {}

    #[cfg(any(
        not(feature = "test-shard-mode"),
        feature = "test-shard-other-01"
    ))]
    #[tokio::test]
    #[ignore = "statement:P2"]
    async fn marked() {}

    #[test]
    #[ignore]
    fn bare() {}

    fn helper() {}
    fn plain_helper() { let _ = "fn plain("; }
}
"#;
        let at = |name: &str| test_sites(source, &test(name)).unwrap();
        let tests = vec!["tests".to_owned()];
        let one = |run| {
            vec![TestSite {
                module: tests.clone(),
                run,
            }]
        };
        assert_eq!(at("tests::plain"), one(Run::Runs));
        assert_eq!(
            at("tests::marked"),
            one(Run::Ignored("statement:P2".into()))
        );
        assert_eq!(at("tests::bare"), one(Run::Ignored(String::new())));
        assert!(at("tests::helper").is_empty());
        assert!(at("other::plain").is_empty());
        assert_eq!(site(Some(source), &test("tests::marked")), Site::Ignored);
        assert_eq!(site(None, &test("tests::marked")), Site::Absent);
        assert_eq!(site(Some(source), &test("tests::plain")), Site::Runnable);
        assert_eq!(site(Some("fn ("), &test("tests::plain")), Site::Unreadable);
    }

    #[test]
    fn b1_every_attribute_form_rustfmt_writes_is_read_and_a_cfg_it_cannot_judge_is_never_runnable_8510()
     {
        let ignored = [
            "mod tests {\n    #[test] #[ignore]\n    fn holds() {}\n}\n",
            "mod tests {\n    #[test]\n    #[ignore =\n        \"slow\"]\n    fn holds() {}\n}\n",
            "mod tests {\n    #[ignore]\n\n    #[test]\n    fn holds() {}\n}\n",
        ];
        for source in ignored {
            assert_eq!(
                site(Some(source), &test("tests::holds")),
                Site::Ignored,
                "{source}"
            );
        }
        let unjudged = [
            "mod tests {\n    #[cfg(feature = \"never\")]\n\n    #[test]\n    fn holds() {}\n}\n",
            "#[cfg(feature = \"never\")] mod tests {\n    #[test]\n    fn holds() {}\n}\n",
            "#[cfg(feature = \"never\")]\n\nmod tests {\n    #[test]\n    fn holds() {}\n}\n",
            "#![cfg(feature = \"never\")]\nmod tests {\n    #[test]\n    fn holds() {}\n}\n",
            "mod tests {\n    #![cfg(unix)]\n    #[test]\n    fn holds() {}\n}\n",
            "mod tests {\n    #[test] #[cfg_attr(miri, ignore)] fn holds() {}\n}\n",
            "mod tests {\n    #[test]\n    #[ignore(reason)]\n    fn holds() {}\n}\n",
            "mod tests {\n    #[cfg(feature = \"test-shard-other-01\")]\n    #[test]\n    fn holds() {}\n}\n",
        ];
        for source in unjudged {
            assert_eq!(
                site(Some(source), &test("tests::holds")),
                Site::Unreadable,
                "{source}"
            );
        }
        let runs = [
            "#[cfg(test)] mod tests { #[test] fn holds() {} }\n",
            "#[cfg(all(test, any(not(feature = \"test-shard-mode\"), feature = \"test-shard-a\")))]\nmod tests {\n    #[test]\n    fn holds() {}\n}\n",
            "#![cfg_attr(all(feature = \"test-seam\", not(test)), allow(dead_code))]\nmod tests {\n    #[test]\n    #[cfg_attr(not(test), ignore)]\n    #[cfg_attr(miri, allow(unused))]\n    fn holds() {}\n}\n",
        ];
        for source in runs {
            assert_eq!(
                site(Some(source), &test("tests::holds")),
                Site::Runnable,
                "{source}"
            );
        }
    }

    #[test]
    fn b1_a_mount_is_judged_by_every_attribute_on_and_around_its_declaration_8510() {
        let source = "#[cfg(test)]\nmod a;\n#[cfg(feature = \"never\")] pub mod b;\n#[cfg(test)]\n\n#[path = \"c_tests.rs\"]\nmod c;\n#[cfg(unix)]\nmod inner {\n    mod d;\n}\ninclude!(\"e.rs\");\n";
        assert_eq!(mount_run(source, 2), Run::Runs);
        assert_eq!(
            mount_run(source, 3),
            Run::Unjudged("#[cfg(feature = \"never\")]".into())
        );
        assert_eq!(mount_run(source, 7), Run::Runs);
        assert_eq!(mount_run(source, 10), Run::Unjudged("#[cfg(unix)]".into()));
        assert_eq!(mount_run(source, 12), Run::Runs);
        assert!(matches!(mount_run(source, 1), Run::Unjudged(_)));
        assert!(matches!(mount_run("mod (", 1), Run::Unjudged(_)));
        let listed = "#[cfg(any(unix, windows))]\nmod a;\n";
        assert_eq!(
            mount_run(listed, 2),
            Run::Unjudged("#[cfg(any(unix, windows))]".into())
        );
    }
}
