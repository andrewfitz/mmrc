//! `#[derive(Describe)]`: implements the `Describe` trait in scope for a struct or enum.

use proc_macro::{TokenStream, TokenTree};

#[proc_macro_derive(Describe)]
pub fn derive_describe(input: TokenStream) -> TokenStream {
    let mut tokens = input.into_iter();
    let mut name = None;
    while let Some(t) = tokens.next() {
        if let TokenTree::Ident(i) = &t {
            let kw = i.to_string();
            if kw == "struct" || kw == "enum" {
                if let Some(TokenTree::Ident(n)) = tokens.next() {
                    name = Some(n.to_string());
                }
                break;
            }
        }
    }
    let name = name.expect("derive(Describe) needs a struct or enum");
    format!("impl Describe for {name} {{ fn name(&self) -> &'static str {{ \"{name}\" }} }}")
        .parse()
        .unwrap()
}
