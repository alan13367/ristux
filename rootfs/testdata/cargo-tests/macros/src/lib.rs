//! One macro that works, and one that panics while the compiler runs it.

use proc_macro::TokenStream;

#[proc_macro]
pub fn seven(_: TokenStream) -> TokenStream {
    "7".parse().unwrap()
}

#[proc_macro]
pub fn broken(_: TokenStream) -> TokenStream {
    panic!("this macro is meant to fail")
}
