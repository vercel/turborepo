use proc_macro::TokenStream;
use quote::quote;
use syn::{
    Attribute, Data, DeriveInput, Fields, LitStr, Variant, parse_macro_input,
    spanned::Spanned,
};

#[proc_macro_derive(Deserializable, attributes(deserializable))]
pub fn derive_deserializable(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand(input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum UnknownFields {
    Warn,
    Deny,
    Allow,
}

fn expand(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    match input.data {
        Data::Struct(data) => match data.fields {
            Fields::Named(fields) => expand_struct(input.ident, fields.named.into_iter().collect(), &input.attrs),
            Fields::Unnamed(fields) if fields.unnamed.len() == 1 => {
                let ident = input.ident;
                Ok(quote! {
                    impl ::turborepo_spanned::Deserializable for #ident {
                        fn deserialize(
                            value: &impl ::turborepo_spanned::DeserializableValue,
                            name: &str,
                            diagnostics: &mut Vec<::turborepo_spanned::DeserializationDiagnostic>,
                        ) -> Option<Self> {
                            ::turborepo_spanned::Deserializable::deserialize(value, name, diagnostics)
                                .map(Self)
                        }
                    }
                })
            }
            _ => Err(syn::Error::new(input.ident.span(), "unsupported struct shape")),
        },
        Data::Enum(data) => expand_enum(input.ident, data.variants.into_iter().collect()),
        _ => Err(syn::Error::new(input.ident.span(), "Deserializable only supports structs and enums")),
    }
}

fn camel_case(name: &str) -> String {
    let mut result = String::with_capacity(name.len());
    for (index, part) in name.split('_').filter(|part| !part.is_empty()).enumerate() {
        if index == 0 {
            result.push_str(part);
        } else {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                result.extend(first.to_uppercase());
                result.push_str(chars.as_str());
            }
        }
    }
    result
}

fn lower_camel(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => {
            let mut result = first.to_lowercase().collect::<String>();
            result.push_str(chars.as_str());
            result
        }
        None => String::new(),
    }
}

fn rename_from_attrs(attrs: &[Attribute]) -> syn::Result<Option<String>> {
    let mut rename = None;
    for attr in attrs {
        if attr.path().is_ident("serde") || attr.path().is_ident("deserializable") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("rename") && rename.is_none() {
                    let value: LitStr = meta.value()?.parse()?;
                    rename = Some(value.value());
                } else if meta.input.peek(syn::Token![=]) {
                    let _: syn::Expr = meta.value()?.parse()?;
                } else if meta.input.peek(syn::token::Paren) {
                    let content;
                    syn::parenthesized!(content in meta.input);
                    let _: proc_macro2::TokenStream = content.parse()?;
                }
                Ok(())
            })?;
        }
    }
    Ok(rename)
}

fn field_required(attrs: &[Attribute]) -> bool {
    let mut required = false;
    for attr in attrs {
        if attr.path().is_ident("deserializable") {
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("required") {
                    required = true;
                }
                Ok(())
            });
        }
    }
    required
}

fn unknown_fields(attrs: &[Attribute]) -> UnknownFields {
    let mut mode = UnknownFields::Warn;
    for attr in attrs {
        if attr.path().is_ident("deserializable") {
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("unknown_fields")
                    && let Ok(value) = meta.value().and_then(|value| value.parse::<LitStr>())
                {
                    mode = match value.value().as_str() {
                        "allow" => UnknownFields::Allow,
                        "deny" => UnknownFields::Deny,
                        _ => UnknownFields::Warn,
                    };
                }
                Ok(())
            });
        }
    }
    mode
}

fn expand_struct(
    ident: syn::Ident,
    fields: Vec<syn::Field>,
    attrs: &[Attribute],
) -> syn::Result<proc_macro2::TokenStream> {
    let mode = unknown_fields(attrs);
    let mut field_entries = Vec::new();
    let mut required_fields = Vec::new();
    for field in fields {
        let Some(field_ident) = field.ident.clone() else {
            return Err(syn::Error::new(field.span(), "expected named field"));
        };
        let key = match rename_from_attrs(&field.attrs)? {
            Some(rename) => rename,
            None => camel_case(&field_ident.to_string()),
        };
        let ty = field.ty;
        if field_required(&field.attrs) {
            required_fields.push((field_ident.clone(), key.clone()));
        }
        field_entries.push((field_ident, key, ty));
    }

    let allowed_keys = field_entries.iter().map(|(_, key, _)| key).collect::<Vec<_>>();
    let match_arms = field_entries.iter().map(|(field_ident, key, ty)| {
        quote! {
            #key => {
                if let Some(field_value) =
                    <#ty as ::turborepo_spanned::Deserializable>::deserialize(&value, key_text, diagnostics)
                {
                    result.#field_ident = field_value;
                }
            }
        }
    });
    let unknown_arm = match mode {
        UnknownFields::Allow => quote! { _ => {} },
        UnknownFields::Warn | UnknownFields::Deny => {
            quote! {
                unknown_key => {
                    const ALLOWED_KEYS: &[&str] = &[#(#allowed_keys),*];
                    diagnostics.push(
                        ::turborepo_spanned::DeserializationDiagnostic::new_unknown_key(
                            unknown_key,
                            key.range(),
                            ALLOWED_KEYS,
                        ),
                    );
                }
            }
        }
    };
    let required_keys = required_fields.iter().map(|(_, key)| key).collect::<Vec<_>>();
    let required_checks = required_fields.iter().map(|(field_ident, key)| {
        quote! {
            if result.#field_ident == Default::default() {
                const REQUIRED_KEYS: &[&str] = &[#(#required_keys),*];
                diagnostics.push(
                    ::turborepo_spanned::DeserializationDiagnostic::new_missing_key(
                        #key,
                        range,
                        REQUIRED_KEYS,
                    ),
                );
            }
        }
    });

    Ok(quote! {
        impl ::turborepo_spanned::Deserializable for #ident {
            fn deserialize(
                value: &impl ::turborepo_spanned::DeserializableValue,
                name: &str,
                diagnostics: &mut Vec<::turborepo_spanned::DeserializationDiagnostic>,
            ) -> Option<Self> {
                struct Visitor;
                impl ::turborepo_spanned::DeserializationVisitor for Visitor {
                    type Output = #ident;
                    const EXPECTED_TYPE: ::turborepo_spanned::VisitableType =
                        ::turborepo_spanned::VisitableType::MAP;

                    fn visit_map(
                        self,
                        members: impl Iterator<
                            Item = Option<(
                                impl ::turborepo_spanned::DeserializableValue,
                                impl ::turborepo_spanned::DeserializableValue,
                            )>,
                        >,
                        range: ::turborepo_spanned::TextRange,
                        name: &str,
                        diagnostics: &mut Vec<::turborepo_spanned::DeserializationDiagnostic>,
                    ) -> Option<Self::Output> {
                        let mut result: #ident = Default::default();
                        for (key, value) in members.flatten() {
                            let Some(key_text) = key.as_str() else {
                                continue;
                            };
                            match key_text {
                                #(#match_arms)*
                                #unknown_arm
                            }
                        }
                        #(#required_checks)*
                        Some(result)
                    }
                }
                value.deserialize(Visitor, name, diagnostics)
            }
        }
    })
}

fn expand_enum(
    ident: syn::Ident,
    variants: Vec<Variant>,
) -> syn::Result<proc_macro2::TokenStream> {
    let mut entries = Vec::new();
    for variant in variants {
        if !matches!(variant.fields, Fields::Unit) {
            return Err(syn::Error::new(variant.span(), "enum variants cannot have fields"));
        }
        let key = match rename_from_attrs(&variant.attrs)? {
            Some(rename) => rename,
            None => lower_camel(&variant.ident.to_string()),
        };
        entries.push((variant.ident, key));
    }
    let allowed = entries.iter().map(|(_, key)| key).collect::<Vec<_>>();
    let arms = entries.iter().map(|(ident, key)| {
        quote! { #key => Some(Self::#ident) }
    });
    Ok(quote! {
        impl ::turborepo_spanned::Deserializable for #ident {
            fn deserialize(
                value: &impl ::turborepo_spanned::DeserializableValue,
                name: &str,
                diagnostics: &mut Vec<::turborepo_spanned::DeserializationDiagnostic>,
            ) -> Option<Self> {
                let variant = <String as ::turborepo_spanned::Deserializable>::deserialize(
                    value,
                    name,
                    diagnostics,
                )?;
                match variant.as_str() {
                    #(#arms),*,
                    unknown_variant => {
                        const ALLOWED_VARIANTS: &[&str] = &[#(#allowed),*];
                        diagnostics.push(
                            ::turborepo_spanned::DeserializationDiagnostic::new_unknown_value(
                                unknown_variant,
                                value.range(),
                                ALLOWED_VARIANTS,
                            ),
                        );
                        None
                    }
                }
            }
        }
    })
}
