use proc_macro2::TokenStream;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

pub fn parse_file(source: &str) -> syn::Result<syn::File> {
    check_file(syn::parse_file(source)?)
}

pub fn check_file(file: syn::File) -> syn::Result<syn::File> {
    checked(file, |scanner, file| scanner.visit_file(file))
}

pub fn check_fn(item: syn::ItemFn) -> syn::Result<syn::ItemFn> {
    checked(item, |scanner, item| scanner.visit_item_fn(item))
}

pub fn check_impl(item: syn::ItemImpl) -> syn::Result<syn::ItemImpl> {
    checked(item, |scanner, item| scanner.visit_item_impl(item))
}

pub fn check_expr(expr: syn::Expr) -> syn::Result<syn::Expr> {
    require_expr(&expr)?;
    Ok(expr)
}

pub fn require_expr(expr: &syn::Expr) -> syn::Result<()> {
    checked((), |scanner, _| scanner.visit_expr(expr))
}

pub fn check_statements(statements: Vec<syn::Stmt>) -> syn::Result<Vec<syn::Stmt>> {
    checked(statements, |scanner, statements| {
        for statement in statements {
            scanner.visit_stmt(statement);
        }
    })
}

fn checked<T>(node: T, scan: impl FnOnce(&mut Verbatim, &T)) -> syn::Result<T> {
    let mut scanner = Verbatim::default();
    scan(&mut scanner, &node);
    scanner.error.map_or(Ok(node), Err)
}

#[derive(Default)]
struct Verbatim {
    error: Option<syn::Error>,
}

impl<'ast> Visit<'ast> for Verbatim {
    // #7906: Syn sends Verbatim nodes, macro bodies and meta lists to visit_token_stream.
    fn visit_macro(&mut self, _: &'ast syn::Macro) {}

    fn visit_meta_list(&mut self, _: &'ast syn::MetaList) {}

    fn visit_expr(&mut self, expr: &'ast syn::Expr) {
        if !matches!(expr, syn::Expr::Verbatim(tokens) if tokens.is_empty()) {
            visit::visit_expr(self, expr);
        }
    }

    fn visit_token_stream(&mut self, tokens: &'ast TokenStream) {
        if self.error.is_none() {
            let span = tokens.span();
            let start = span.start();
            self.error = Some(syn::Error::new(
                span,
                format!(
                    "cannot inspect opaque Rust syntax (Syn Verbatim) at {}:{}",
                    start.line,
                    start.column + 1
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_opaque_syntax_at_any_depth() {
        for source in [
            "const impl Trait for Value { fn run() { work(); } }",
            "const trait Trait { fn run() { work(); } }",
            "fn run() { const impl Trait for Value { fn run() { work(); } } }",
            "impl Value { fn opaque(); }",
            "trait Trait { pub fn opaque() { work(); } }",
            "fn run() { become work(); }",
            "fn run(value: Value) { let box inner = value; }",
            "type Opaque = builtin # hidden(work());",
        ] {
            let file = syn::parse_file(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            let err = check_file(file).err().expect(source);
            assert!(err.to_string().contains("Syn Verbatim"), "{source}: {err}");
        }
    }

    #[test]
    fn accepts_empty_statements_and_macro_token_trees() {
        parse_file(
            "#[custom(const impl Example)] fn run() { ; macro_rules! m { () => { const impl T for V {} } } }",
        )
        .expect("empty statements and macro tokens are ordinary syntax");
    }
}
