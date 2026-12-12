mod admin;
mod config;
mod rustc;
mod utils;

use proc_macro::TokenStream;
use syn::parse::{Parse, Parser};
use syn::{Error, ItemEnum, ItemStruct, Meta, parse_macro_input};

pub(crate) type Result<T> = std::result::Result<T, Error>;

#[proc_macro_attribute]
pub fn admin_command_dispatch(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute_macro::<ItemEnum, _>(args, input, admin::command_dispatch)
}

#[proc_macro_attribute]
pub fn config_example(args: TokenStream, input: TokenStream) -> TokenStream {
    attribute_macro::<ItemStruct, _>(args, input, config::generate_example)
}

#[proc_macro]
pub fn rustc_flags_capture(args: TokenStream) -> TokenStream {
    rustc::flags_capture(args)
}

#[proc_macro]
pub fn rustc_version(args: TokenStream) -> TokenStream {
    rustc::version(args)
}

fn attribute_macro<I, F>(args: TokenStream, input: TokenStream, func: F) -> TokenStream
where
    F: Fn(I, &[Meta]) -> Result<TokenStream>,
    I: Parse,
{
    let item = parse_macro_input!(input as I);
    syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated
        .parse(args)
        .map(|args| args.iter().cloned().collect::<Vec<_>>())
        .and_then(|ref args| func(item, args))
        .unwrap_or_else(|e| e.to_compile_error().into())
}
