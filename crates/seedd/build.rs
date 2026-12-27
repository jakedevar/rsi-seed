// #9520: the commit this daemon was built from, for GetDaemonInfo.
#[path = "../rsi-common/build_support/build_identity.rs"]
mod build_identity;

use std::path::PathBuf;
use syn::visit::Visit;
use syn::{Expr, Lit, Pat};

/// #9531: collect the actual short and long dispatch arms. Keep references
/// to module lists as Rust paths so the compiler resolves them. A new form
/// of dispatch must teach the inventory how to describe it at build time.
#[derive(Default)]
struct Dispatch {
    matches: usize,
    names: Vec<String>,
    groups: Vec<String>,
}

impl<'ast> Visit<'ast> for Dispatch {
    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        if let Expr::MethodCall(call) = &*node.expr
            && call.method == "as_str"
            && let Expr::Field(field) = &*call.receiver
            && matches!(&field.member, syn::Member::Named(name) if name == "method")
        {
            self.matches += 1;
            for arm in &node.arms {
                match (&arm.pat, &arm.guard) {
                    (Pat::Lit(literal), None) => {
                        let Lit::Str(name) = &literal.lit else {
                            panic!("expected an RPC name")
                        };
                        self.names.push(name.value());
                    }
                    (_, Some((_, guard))) => {
                        let Expr::MethodCall(test) = &**guard else {
                            panic!("expected METHODS.contains")
                        };
                        assert_eq!(test.method, "contains");
                        let Expr::Path(path) = &*test.receiver else {
                            panic!("expected a module's METHODS")
                        };
                        let mut parts: Vec<_> = path
                            .path
                            .segments
                            .iter()
                            .map(|s| s.ident.to_string())
                            .collect();
                        assert_eq!(parts.last().map(String::as_str), Some("METHODS"));
                        if parts[0] != "crate" {
                            parts.insert(0, "crate".to_owned());
                        }
                        self.groups.push(parts.join("::"));
                    }
                    (Pat::Wild(_), None) => {}
                    _ => panic!("unknown RPC dispatch pattern in server.rs"),
                }
            }
        }
        syn::visit::visit_expr_match(self, node);
    }
}

fn main() {
    let _ = build_identity::emit_build_sha();
    for read in [
        "build.rs",
        "../rsi-common/build_support/build_identity.rs",
        "src/server.rs",
    ] {
        println!("cargo:rerun-if-changed={read}");
    }
    let source = std::fs::read_to_string("src/server.rs").expect("read server");
    let server = syn::parse_file(&source).expect("parse server");
    let mut dispatch = Dispatch::default();
    dispatch.visit_file(&server);
    assert_eq!(dispatch.matches, 2, "expected handle and respond dispatch");
    // The generated file names these modules. A shared build directory last
    // used by a commit that has one of them reruns where it is missing.
    for group in &dispatch.groups {
        let module = group
            .trim_start_matches("crate::")
            .trim_end_matches("::METHODS")
            .replace("::", "/");
        println!("cargo:rerun-if-changed=src/{module}.rs");
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(
        out.join("served_methods.rs"),
        format!("&[&{:?}, {}]", dispatch.names, dispatch.groups.join(", ")),
    )
    .expect("write RPC inventory");
}
