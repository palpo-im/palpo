use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{ToTokens, quote};
use syn::{Error, Fields, Ident, ItemEnum, Meta, Variant};

use crate::Result;
use crate::utils::camel_to_snake_string;

pub(super) fn command_dispatch(item: ItemEnum, _args: &[Meta]) -> Result<TokenStream> {
    let name = &item.ident;
    let arm: Vec<TokenStream2> = item
        .variants
        .iter()
        .map(dispatch_arm)
        .collect::<Result<Vec<_>>>()?;
    let switch = quote! {
        #[allow(clippy::large_stack_frames)] //TODO: fixme
        pub(super) async fn process(
            command: #name,
            context: &crate::admin::Context<'_>
        ) -> AppResult<()> {
            use #name::*;
            #[allow(non_snake_case)]
            match command {
                #( #arm )*
            }
        }
    };

    Ok([item.into_token_stream(), switch]
        .into_iter()
        .collect::<TokenStream2>()
        .into())
}

fn dispatch_arm(v: &Variant) -> Result<TokenStream2> {
    let name = &v.ident;
    let target = camel_to_snake_string(&format!("{name}"));
    let handler = Ident::new(&target, name.span());
    let res = match &v.fields {
        Fields::Named(fields) => {
            let field = fields.named.iter().filter_map(|f| f.ident.as_ref());
            let arg = field.clone();
            quote! {
                #name { #( #field ),* } => {
                    Box::pin(#handler(context, #( #arg ),*)).await
                },
            }
        }
        Fields::Unnamed(fields) => {
            if fields.unnamed.len() != 1 {
                return Err(Error::new_spanned(
                    fields,
                    "expected exactly one subcommand",
                ));
            }
            quote! {
                #name(payload) => {
                    Box::pin(#handler::process(payload, context)).await
                }
            }
        }
        Fields::Unit => {
            quote! {
                #name => {
                    Box::pin(#handler(context)).await
                },
            }
        }
    };

    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_binds_a_value_independent_of_the_payload_type() {
        let v: Variant = syn::parse_quote!(Room(crate::commands::RoomCommand<String>));
        let tokens = dispatch_arm(&v).unwrap();
        let _: syn::Arm = syn::parse2(tokens.clone()).unwrap();
        assert_eq!(
            tokens.to_string(),
            quote! {
                Room(payload) => { Box::pin(room::process(payload, context)).await }
            }
            .to_string()
        );
    }

    #[test]
    fn rejects_tuple_commands_with_the_wrong_arity() {
        for v in [syn::parse_quote!(Room()), syn::parse_quote!(Room(A, B))] {
            assert!(dispatch_arm(&v).is_err());
        }
    }
}
