//! Compile-time macros for easyfix.
//!
//! Literal validation used by `easyfix_core::fix_str!`.

use proc_macro::TokenStream;
use quote::quote;
use syn::{Error, LitStr, parse_macro_input};

const fn is_non_control_ascii_char(byte: u8) -> bool {
    byte > 0x1f && byte < 0x7f
}

/// Validates a printable ASCII string literal and returns that literal.
#[doc(hidden)]
#[proc_macro]
pub fn validate_fix_str(ts: TokenStream) -> TokenStream {
    let input = parse_macro_input!(ts as LitStr);

    for (i, c) in input.value().bytes().enumerate() {
        if !is_non_control_ascii_char(c) {
            let err = Error::new(input.span(), format!("wrong byte found at position {i}"))
                .to_compile_error();
            // Keep the expansion a valid expression after emitting the error,
            // so the wrapper does not add an unrelated syntax error.
            return quote!({ #err "" }).into();
        }
    }

    quote!(#input).into()
}
