//! Procedural macros for declaring checked Rust exports to Ogma.
//!
//! The generated output contains static descriptors, owned record conversions and
//! checked typed adapter factories. JavaScript objects cross the boundary only
//! as ordinary data records; Rust layout and references are never exposed.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::{
    Attribute, Data, DeriveInput, Fields, FnArg, GenericParam, ImplItem, ItemFn, ItemImpl, Lit,
    LitStr, Meta, Pat, ReturnType, Type, Visibility, parse_macro_input, spanned::Spanned,
};

const MAX_EXPORT_NAME_BYTES: usize = 128;
// Keep this bit aligned with ogma_embedding::EFFECT_MAY_SUSPEND. This
// proc-macro crate deliberately does not depend on the embedding crate.
const EFFECT_MAY_SUSPEND: u32 = 1 << 3;
const SUPPORTED_EFFECTS: u32 = (1 << 0) | (1 << 1) | (1 << 2) | (1 << 4);

/// Derives a static, versioned metadata descriptor for a public Rust struct or enum.
///
/// Supported fields include bool, fixed-width integers through 64 bits, f32,
/// f64, String, and recursive Option/Result forms over those leaf types or other
/// exported structs/enums. Generic types, aliases, private fields and references
/// are rejected. The derive emits owned JavaScript record conversions; it never
/// exposes Rust memory layout or long-lived Rust references.
#[proc_macro_derive(OgmaExport, attributes(ogma))]
pub fn derive_ogma_export(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand_derive(input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Marks a public free function or an inherent impl block as a Rust host export.
///
/// Free functions and associated functions without a receiver also receive a
/// hidden typed binding factory. Automatic adapters support primitives, checked
/// safe-integer i64/u64, owned String, exported record types, Option<T> and
/// Result<T, E> over supported values. Async exports use the host-managed Rust
/// task bridge; borrowed returns and Rust object receiver proxies remain unsupported.
#[proc_macro_attribute]
pub fn ogma_export(attributes: TokenStream, item: TokenStream) -> TokenStream {
    let options = parse_macro_input!(attributes as ExportOptions);
    let item_tokens = TokenStream2::from(item.clone());

    let expanded = if let Ok(function) = syn::parse::<ItemFn>(item.clone()) {
        expand_function(function, options)
    } else if let Ok(implementation) = syn::parse::<ItemImpl>(item) {
        expand_impl(implementation, options)
    } else {
        Err(syn::Error::new(
            Span::call_site(),
            "ogma_export can only annotate a public free function or an inherent impl block",
        ))
    };

    match expanded {
        Ok(tokens) => tokens.into(),
        Err(error) => {
            let diagnostic = error.into_compile_error();
            quote!(#item_tokens #diagnostic).into()
        }
    }
}

#[derive(Clone, Default)]
struct ExportOptions {
    name: Option<LitStr>,
    id: Option<u64>,
    required_capabilities: u64,
    required_capabilities_set: bool,
    effects: u32,
    effects_set: bool,
}

impl syn::parse::Parse for ExportOptions {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let mut options = Self::default();
        let mut seen_name = false;
        let mut seen_id = false;
        let mut seen_capabilities = false;
        let mut seen_effects = false;

        while !input.is_empty() {
            let key: syn::Ident = input.parse()?;
            input.parse::<syn::Token![=]>()?;
            let value: Lit = input.parse()?;

            match key.to_string().as_str() {
                "name" => {
                    if seen_name {
                        return Err(syn::Error::new(key.span(), "duplicate name option"));
                    }
                    seen_name = true;
                    let value_span = value.span();
                    let Lit::Str(value) = value else {
                        return Err(syn::Error::new(value_span, "name must be a string literal"));
                    };
                    validate_export_name(&value)?;
                    options.name = Some(value);
                }
                "id" => {
                    if seen_id {
                        return Err(syn::Error::new(key.span(), "duplicate id option"));
                    }
                    seen_id = true;
                    let value_span = value.span();
                    let Lit::Int(value) = value else {
                        return Err(syn::Error::new(value_span, "id must be an integer literal"));
                    };
                    let parsed = value.base10_parse::<u64>()?;
                    if parsed == 0 {
                        return Err(syn::Error::new(value.span(), "export id must be non-zero"));
                    }
                    options.id = Some(parsed);
                }
                "required_capabilities" | "capabilities" => {
                    if seen_capabilities {
                        return Err(syn::Error::new(
                            key.span(),
                            "duplicate required_capabilities option",
                        ));
                    }
                    seen_capabilities = true;
                    options.required_capabilities_set = true;
                    let value_span = value.span();
                    let Lit::Int(value) = value else {
                        return Err(syn::Error::new(
                            value_span,
                            "required_capabilities must be an integer literal bitset",
                        ));
                    };
                    options.required_capabilities = value.base10_parse::<u64>()?;
                }
                "effects" => {
                    if seen_effects {
                        return Err(syn::Error::new(key.span(), "duplicate effects option"));
                    }
                    seen_effects = true;
                    options.effects_set = true;
                    let value_span = value.span();
                    let Lit::Int(value) = value else {
                        return Err(syn::Error::new(
                            value_span,
                            "effects must be an integer literal bitset",
                        ));
                    };
                    options.effects = value.base10_parse::<u32>()?;
                    if options.effects & !SUPPORTED_EFFECTS != 0 {
                        return Err(syn::Error::new(
                            value.span(),
                            "unsupported or suspending effects are not exportable in ABI v1",
                        ));
                    }
                }
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        "unknown ogma export option; expected name, id, required_capabilities or effects",
                    ));
                }
            }

            if input.peek(syn::Token![,]) {
                input.parse::<syn::Token![,]>()?;
            } else if !input.is_empty() {
                return Err(input.error("expected a comma between ogma export options"));
            }
        }

        Ok(options)
    }
}

fn options_from_attributes(attributes: &[Attribute]) -> syn::Result<ExportOptions> {
    let mut found = None;
    for attribute in attributes {
        if attribute.path().is_ident("ogma") {
            if found.is_some() {
                return Err(syn::Error::new(
                    attribute.span(),
                    "duplicate ogma metadata attribute",
                ));
            }
            found = Some(attribute.parse_args::<ExportOptions>()?);
        }
    }
    Ok(found.unwrap_or_default())
}

fn validate_export_name(name: &LitStr) -> syn::Result<()> {
    let value = name.value();
    if value.is_empty() || value.len() > MAX_EXPORT_NAME_BYTES || value.as_bytes().contains(&0) {
        return Err(syn::Error::new(
            name.span(),
            "export name must be non-empty, contain no NUL byte and fit the 128-byte host name limit",
        ));
    }
    Ok(())
}

fn validate_options(options: &ExportOptions) -> syn::Result<()> {
    if let Some(name) = &options.name {
        validate_export_name(name)?;
    }
    if options.effects & !SUPPORTED_EFFECTS != 0 {
        return Err(syn::Error::new(
            Span::call_site(),
            "unsupported or suspending effects are not exportable in ABI v1",
        ));
    }
    Ok(())
}

fn conditional_meta(meta: &Meta) -> syn::Result<Option<Meta>> {
    if meta.path().is_ident("cfg") {
        return Ok(Some(meta.clone()));
    }
    if !meta.path().is_ident("cfg_attr") {
        return Ok(None);
    }
    let Meta::List(list) = meta else {
        return Err(syn::Error::new(
            meta.span(),
            "cfg_attr must have a condition and nested attributes",
        ));
    };
    let nested = list
        .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)?;
    let mut nested = nested.into_iter();
    let condition = nested
        .next()
        .ok_or_else(|| syn::Error::new(meta.span(), "cfg_attr requires a condition"))?;
    let mut conditional = Vec::new();
    for attribute in nested {
        if let Some(attribute) = conditional_meta(&attribute)? {
            conditional.push(attribute);
        }
    }
    if conditional.is_empty() {
        return Ok(None);
    }
    Ok(Some(syn::parse2(
        quote!(cfg_attr(#condition, #(#conditional),*)),
    )?))
}

fn conditional_attributes(attributes: &[Attribute]) -> syn::Result<Vec<Attribute>> {
    let mut conditional = Vec::new();
    for attribute in attributes {
        if let Some(meta) = conditional_meta(&attribute.meta)? {
            let mut filtered = attribute.clone();
            filtered.meta = meta;
            conditional.push(filtered);
        }
    }
    Ok(conditional)
}

fn expand_derive(input: DeriveInput) -> syn::Result<TokenStream2> {
    if !matches!(&input.vis, Visibility::Public(_)) {
        return Err(syn::Error::new(
            input.vis.span(),
            "Ogma-exported types must be declared pub",
        ));
    }
    validate_generics(&input.generics, "generic exported types are not supported")?;
    let options = options_from_attributes(&input.attrs)?;
    validate_options(&options)?;
    if options.required_capabilities_set || options.effects_set {
        return Err(syn::Error::new(
            input.span(),
            "capabilities and effects are only valid for function exports",
        ));
    }

    let type_name = &input.ident;
    let type_descriptor_name = format_ident!("__OGMA_EXPORT_TYPE_{}", type_name);
    let exported_name = options
        .name
        .as_ref()
        .map(|name| quote!(#name))
        .unwrap_or_else(|| quote!(stringify!(#type_name)));
    let type_id = options.id.map(|id| quote!(#id)).unwrap_or_else(|| {
        quote!(::ogma_embedding::stable_export_id(concat!(
            module_path!(),
            "::",
            stringify!(#type_name)
        )))
    });
    let rust_path = quote!(concat!(module_path!(), "::", stringify!(#type_name)));

    let (kind, fields, variants, value_impl) = match &input.data {
        Data::Struct(data) => {
            let fields = describe_fields(&data.fields, true)?;
            let value_impl = generate_struct_value_impl(type_name, &data.fields);
            (
                quote!(::ogma_embedding::ExportedTypeKind::Struct),
                fields,
                Vec::new(),
                value_impl,
            )
        }
        Data::Enum(data) => {
            let mut variants = Vec::new();
            for variant in &data.variants {
                validate_enum_variant_fields(&variant.fields)?;
                let name = LitStr::new(&variant.ident.to_string(), variant.ident.span());
                let fields = describe_fields(&variant.fields, false)?;
                variants.push(quote! {
                    ::ogma_embedding::ExportVariantDescriptor {
                        name: #name,
                        fields: &[#(#fields),*],
                    }
                });
            }
            let value_impl = generate_enum_value_impl(type_name, &data.variants);
            (
                quote!(::ogma_embedding::ExportedTypeKind::Enum),
                Vec::new(),
                variants,
                value_impl,
            )
        }
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span(),
                "unions cannot be exported because their active field and layout are not represented",
            ));
        }
    };

    Ok(quote! {
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub static #type_descriptor_name: ::ogma_embedding::ExportTypeDescriptor =
            ::ogma_embedding::ExportTypeDescriptor {
                metadata_abi_major: ::ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
                metadata_abi_minor: ::ogma_embedding::EXPORT_METADATA_ABI_MINOR,
                runtime_abi_major: ::ogma_embedding::ABI_VERSION,
                runtime_abi_minor: ::ogma_embedding::ABI_MINOR,
                type_id: #type_id,
                name: #exported_name,
                rust_path: #rust_path,
                kind: #kind,
                fields: &[#(#fields),*],
                variants: &[#(#variants),*],
            };

        impl ::ogma_embedding::OgmaExport for #type_name {
            fn export_descriptor() -> &'static ::ogma_embedding::ExportTypeDescriptor {
                &#type_descriptor_name
            }
        }

        impl ::ogma_embedding::OgmaType for #type_name {
            fn rust_type_name() -> String {
                stringify!(#type_name).to_owned()
            }
        }

        impl ::ogma_embedding::OgmaValue for #type_name {
            #value_impl
        }
    })
}

fn generate_struct_value_impl(type_name: &syn::Ident, fields: &Fields) -> TokenStream2 {
    let _ = type_name;
    let bindings = match fields {
        Fields::Named(named) => named.named.iter().enumerate().map(|(index, field)| {
            let name = field.ident.as_ref().expect("named field");
            let key = LitStr::new(&name.to_string(), name.span());
            let local = format_ident!("__ogma_field_{index}");
            let ty = &field.ty;
            quote! {
                let __ogma_raw = context.read_own_property(value, #key)
                    .map_err(::ogma_embedding::HostError::Runtime)?;
                let #local = <#ty as ::ogma_embedding::FromOgmaValue>::from_ogma_value(context, __ogma_raw)?;
            }
        }).collect::<Vec<_>>(),
        Fields::Unnamed(unnamed) => unnamed.unnamed.iter().enumerate().map(|(index, field)| {
            let key = LitStr::new(&index.to_string(), field.span());
            let local = format_ident!("__ogma_field_{index}");
            let ty = &field.ty;
            quote! {
                let __ogma_raw = context.read_own_property(value, #key)
                    .map_err(::ogma_embedding::HostError::Runtime)?;
                let #local = <#ty as ::ogma_embedding::FromOgmaValue>::from_ogma_value(context, __ogma_raw)?;
            }
        }).collect::<Vec<_>>(),
        Fields::Unit => Vec::new(),
    };
    let constructor = match fields {
        Fields::Named(named) => {
            let entries = named.named.iter().enumerate().map(|(index, field)| {
                let name = field.ident.as_ref().expect("named field");
                let local = format_ident!("__ogma_field_{index}");
                quote!(#name: #local)
            });
            quote!(Self { #(#entries),* })
        }
        Fields::Unnamed(unnamed) => {
            let entries =
                (0..unnamed.unnamed.len()).map(|index| format_ident!("__ogma_field_{index}"));
            quote!(Self(#(#entries),*))
        }
        Fields::Unit => quote!(Self),
    };
    let writes = match fields {
        Fields::Named(named) => named.named.iter().enumerate().map(|(index, field)| {
            let name = field.ident.as_ref().expect("named field");
            let key = LitStr::new(&name.to_string(), name.span());
            let member = syn::Member::Named(name.clone());
            let ty = &field.ty;
            let local = format_ident!("__ogma_value_{index}");
            quote! {
                let #local = <#ty as ::ogma_embedding::ToOgmaValue>::to_ogma_value(&self.#member, context)?;
                context.define_own_data_property(object, #key, #local)
                    .map_err(::ogma_embedding::HostError::Runtime)?;
            }
        }).collect::<Vec<_>>(),
        Fields::Unnamed(unnamed) => unnamed.unnamed.iter().enumerate().map(|(index, field)| {
            let key = LitStr::new(&index.to_string(), field.span());
            let member = syn::Member::Unnamed(syn::Index::from(index));
            let ty = &field.ty;
            let local = format_ident!("__ogma_value_{index}");
            quote! {
                let #local = <#ty as ::ogma_embedding::ToOgmaValue>::to_ogma_value(&self.#member, context)?;
                context.define_own_data_property(object, #key, #local)
                    .map_err(::ogma_embedding::HostError::Runtime)?;
            }
        }).collect::<Vec<_>>(),
        Fields::Unit => Vec::new(),
    };

    quote! {
        fn from_ogma_value(
            context: &mut ::ogma_embedding::HostCallContext<'_>,
            value: ::ogma_embedding::Value,
        ) -> Result<Self, ::ogma_embedding::HostError> {
            if value.value_type() != ::ogma_embedding::ValueType::Object {
                return Err(context.type_error("expected an ordinary JavaScript record"));
            }
            #(#bindings)*
            Ok(#constructor)
        }

        fn to_ogma_value(
            &self,
            context: &mut ::ogma_embedding::HostCallContext<'_>,
        ) -> Result<::ogma_embedding::Value, ::ogma_embedding::HostError> {
            context.with_rooted_object(|context, object| {
                #(#writes)*
                Ok(object)
            })
        }
    }
}

fn generate_enum_value_impl(
    _type_name: &syn::Ident,
    variants: &syn::punctuated::Punctuated<syn::Variant, syn::Token![,]>,
) -> TokenStream2 {
    let read_arms = variants.iter().map(|variant| {
        let variant_name = &variant.ident;
        let variant_tag = LitStr::new(&variant_name.to_string(), variant_name.span());
        let fields = match &variant.fields {
            Fields::Named(named) => {
                let reads = named.named.iter().enumerate().map(|(index, field)| {
                    let name = field.ident.as_ref().expect("named enum field");
                    let key = LitStr::new(&name.to_string(), name.span());
                    let local = format_ident!("__ogma_field_{index}");
                    let ty = &field.ty;
                    quote! {
                        let __ogma_raw = context.read_own_property(value, #key)
                            .map_err(::ogma_embedding::HostError::Runtime)?;
                        let #local = <#ty as ::ogma_embedding::FromOgmaValue>::from_ogma_value(context, __ogma_raw)?;
                    }
                });
                let constructor = named.named.iter().enumerate().map(|(index, field)| {
                    let name = field.ident.as_ref().expect("named enum field");
                    let local = format_ident!("__ogma_field_{index}");
                    quote!(#name: #local)
                });
                quote! { #(#reads)* Ok(Self::#variant_name { #(#constructor),* }) }
            }
            Fields::Unnamed(unnamed) => {
                let reads = unnamed.unnamed.iter().enumerate().map(|(index, field)| {
                    let key = LitStr::new(&index.to_string(), field.span());
                    let local = format_ident!("__ogma_field_{index}");
                    let ty = &field.ty;
                    quote! {
                        let __ogma_raw = context.read_own_property(value, #key)
                            .map_err(::ogma_embedding::HostError::Runtime)?;
                        let #local = <#ty as ::ogma_embedding::FromOgmaValue>::from_ogma_value(context, __ogma_raw)?;
                    }
                });
                let constructor = (0..unnamed.unnamed.len()).map(|index| format_ident!("__ogma_field_{index}"));
                quote! { #(#reads)* Ok(Self::#variant_name(#(#constructor),*)) }
            }
            Fields::Unit => quote!(Ok(Self::#variant_name)),
        };
        quote!(#variant_tag => { #fields })
    }).collect::<Vec<_>>();

    let write_arms = variants.iter().map(|variant| {
        let variant_name = &variant.ident;
        let variant_tag = LitStr::new(&variant_name.to_string(), variant_name.span());
        let tag_value = quote! {
            let __ogma_variant = context.create_string(#variant_tag)
                .map_err(::ogma_embedding::HostError::Runtime)?;
            context.define_own_data_property(object, "__ogma_variant", __ogma_variant)
                .map_err(::ogma_embedding::HostError::Runtime)?;
        };
        match &variant.fields {
            Fields::Named(named) => {
                let pattern = named.named.iter().map(|field| field.ident.as_ref().expect("field"));
                let writes = named.named.iter().enumerate().map(|(index, field)| {
                    let name = field.ident.as_ref().expect("field");
                    let key = LitStr::new(&name.to_string(), name.span());
                    let ty = &field.ty;
                    let local = name;
                    let value = format_ident!("__ogma_value_{index}");
                    quote! {
                        let #value = <#ty as ::ogma_embedding::ToOgmaValue>::to_ogma_value(#local, context)?;
                        context.define_own_data_property(object, #key, #value)
                            .map_err(::ogma_embedding::HostError::Runtime)?;
                    }
                });
                quote! {
                    Self::#variant_name { #(#pattern),* } => {
                        context.with_rooted_object(|context, object| {
                            #tag_value
                            #(#writes)*
                            Ok(object)
                        })
                    }
                }
            }
            Fields::Unnamed(unnamed) => {
                let pattern = (0..unnamed.unnamed.len()).map(|index| format_ident!("__ogma_field_{index}"));
                let writes = unnamed.unnamed.iter().enumerate().map(|(index, field)| {
                    let key = LitStr::new(&index.to_string(), field.span());
                    let ty = &field.ty;
                    let local = format_ident!("__ogma_field_{index}");
                    let value = format_ident!("__ogma_value_{index}");
                    quote! {
                        let #value = <#ty as ::ogma_embedding::ToOgmaValue>::to_ogma_value(#local, context)?;
                        context.define_own_data_property(object, #key, #value)
                            .map_err(::ogma_embedding::HostError::Runtime)?;
                    }
                });
                quote! {
                    Self::#variant_name(#(#pattern),*) => {
                        context.with_rooted_object(|context, object| {
                            #tag_value
                            #(#writes)*
                            Ok(object)
                        })
                    }
                }
            }
            Fields::Unit => quote! {
                Self::#variant_name => {
                    context.with_rooted_object(|context, object| {
                        #tag_value
                        Ok(object)
                    })
                }
            },
        }
    }).collect::<Vec<_>>();

    if variants.is_empty() {
        quote! {
            fn from_ogma_value(
                context: &mut ::ogma_embedding::HostCallContext<'_>,
                _value: ::ogma_embedding::Value,
            ) -> Result<Self, ::ogma_embedding::HostError> {
                Err(context.type_error("an empty Rust enum has no JavaScript representation"))
            }

            fn to_ogma_value(
                &self,
                _context: &mut ::ogma_embedding::HostCallContext<'_>,
            ) -> Result<::ogma_embedding::Value, ::ogma_embedding::HostError> {
                match *self {}
            }
        }
    } else {
        quote! {
            fn from_ogma_value(
                context: &mut ::ogma_embedding::HostCallContext<'_>,
                value: ::ogma_embedding::Value,
            ) -> Result<Self, ::ogma_embedding::HostError> {
                if value.value_type() != ::ogma_embedding::ValueType::Object {
                    return Err(context.type_error("expected an ordinary JavaScript enum record"));
                }
                let tag_value = context.read_own_property(value, "__ogma_variant")
                    .map_err(::ogma_embedding::HostError::Runtime)?;
                let tag = <String as ::ogma_embedding::FromOgmaValue>::from_ogma_value(context, tag_value)?;
                match tag.as_str() {
                    #(#read_arms,)*
                    _ => Err(context.type_error("unknown Rust enum variant discriminator")),
                }
            }

            fn to_ogma_value(
                &self,
                context: &mut ::ogma_embedding::HostCallContext<'_>,
            ) -> Result<::ogma_embedding::Value, ::ogma_embedding::HostError> {
                match self {
                    #(#write_arms,)*
                }
            }
        }
    }
}

fn validate_enum_variant_fields(fields: &Fields) -> syn::Result<()> {
    if let Fields::Named(named) = fields {
        for field in &named.named {
            if let Some(ident) = field.ident.as_ref()
                && ident == "__ogma_variant"
            {
                return Err(syn::Error::new(
                    ident.span(),
                    "__ogma_variant is reserved for the Ogma enum discriminator",
                ));
            }
        }
    }
    Ok(())
}

fn describe_fields(fields: &Fields, require_public: bool) -> syn::Result<Vec<TokenStream2>> {
    let mut described = Vec::new();
    match fields {
        Fields::Named(named) => {
            for field in &named.named {
                if require_public && !matches!(&field.vis, Visibility::Public(_)) {
                    return Err(syn::Error::new(
                        field.vis.span(),
                        "all fields of an exported struct must be pub",
                    ));
                }
                let name = field.ident.as_ref().expect("named field");
                let name = LitStr::new(&name.to_string(), name.span());
                let ty = describe_value_type(&field.ty, false, false)?;
                described.push(quote! {
                    ::ogma_embedding::ExportFieldDescriptor {
                        name: #name,
                        value_type: #ty,
                    }
                });
            }
        }
        Fields::Unnamed(unnamed) => {
            for (index, field) in unnamed.unnamed.iter().enumerate() {
                if require_public && !matches!(&field.vis, Visibility::Public(_)) {
                    return Err(syn::Error::new(
                        field.vis.span(),
                        "all fields of an exported tuple struct must be pub",
                    ));
                }
                let name = LitStr::new(&index.to_string(), field.span());
                let ty = describe_value_type(&field.ty, false, false)?;
                described.push(quote! {
                    ::ogma_embedding::ExportFieldDescriptor {
                        name: #name,
                        value_type: #ty,
                    }
                });
            }
        }
        Fields::Unit => {}
    }
    Ok(described)
}

struct ValueTypeInfo {
    kind: TokenStream2,
    name: String,
    arguments: Vec<ValueTypeInfo>,
}

fn describe_value_type(
    ty: &Type,
    allow_str_reference: bool,
    allow_unit: bool,
) -> syn::Result<TokenStream2> {
    let info = parse_value_type(ty, allow_str_reference, allow_unit)?;
    Ok(value_type_descriptor_tokens(&info))
}

fn value_type_descriptor_tokens(info: &ValueTypeInfo) -> TokenStream2 {
    let kind = &info.kind;
    let name = LitStr::new(&info.name, Span::call_site());
    let arguments = info.arguments.iter().map(value_type_descriptor_tokens);
    quote! {
        ::ogma_embedding::ExportValueTypeDescriptor {
            kind: #kind,
            rust_type: #name,
            arguments: &[#(#arguments),*],
        }
    }
}

fn is_option_type(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Path(path)
            if path.qself.is_none()
                && path.path.segments.last().is_some_and(|segment| segment.ident == "Option")
    )
}

fn parse_value_type(
    ty: &Type,
    allow_str_reference: bool,
    allow_unit: bool,
) -> syn::Result<ValueTypeInfo> {
    match ty {
        Type::Tuple(tuple) if tuple.elems.is_empty() && allow_unit => Ok(ValueTypeInfo {
            kind: quote!(::ogma_embedding::ExportValueKind::Unit),
            name: "()".to_owned(),
            arguments: Vec::new(),
        }),
        Type::Reference(reference) => {
            if reference.lifetime.is_some() {
                return Err(syn::Error::new(
                    reference.span(),
                    "explicit lifetimes are not supported in exported signatures",
                ));
            }
            if !allow_str_reference
                || reference.mutability.is_some()
                || !matches!(reference.elem.as_ref(), Type::Path(path) if path.qself.is_none() && path.path.is_ident("str"))
            {
                return Err(syn::Error::new(
                    reference.span(),
                    "only an elided shared &str input is supported; borrowed return values and other references are not exportable",
                ));
            }
            Ok(ValueTypeInfo {
                kind: quote!(::ogma_embedding::ExportValueKind::Str),
                name: "&str".to_owned(),
                arguments: Vec::new(),
            })
        }
        Type::Path(path) if path.qself.is_none() => {
            let path_segments = path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>();
            let path_last = path_segments.last().map(String::as_str).unwrap_or_default();
            if path_last == "Option" || path_last == "Result" {
                let allowed_path = (path_segments.len() == 1 && path_segments[0] == path_last)
                    || (path_segments.len() == 3
                        && matches!(path_segments[0].as_str(), "std" | "core")
                        && ((path_last == "Option" && path_segments[1] == "option")
                            || (path_last == "Result" && path_segments[1] == "result")));
                if !allowed_path {
                    return Err(syn::Error::new(
                        path.path.span(),
                        "Option and Result must use canonical Rust paths; aliases and custom types are not exportable",
                    ));
                }
                let angle_arguments =
                    match &path.path.segments.last().expect("non-empty path").arguments {
                        syn::PathArguments::AngleBracketed(arguments) => arguments,
                        _ => {
                            return Err(syn::Error::new(
                                path.span(),
                                "Option and Result require explicit type arguments",
                            ));
                        }
                    };
                let type_arguments = angle_arguments
                    .args
                    .iter()
                    .map(|argument| match argument {
                        syn::GenericArgument::Type(ty) => Ok(ty),
                        _ => Err(syn::Error::new(
                            argument.span(),
                            "only concrete type arguments are supported in Option and Result",
                        )),
                    })
                    .collect::<syn::Result<Vec<_>>>()?;
                let expected = if path_last == "Option" { 1 } else { 2 };
                if type_arguments.len() != expected {
                    return Err(syn::Error::new(
                        angle_arguments.span(),
                        if path_last == "Option" {
                            "Option requires exactly one supported type argument"
                        } else {
                            "Result requires exactly two supported type arguments"
                        },
                    ));
                }
                let allow_unit_arguments = path_last == "Result";
                if path_last == "Option"
                    && matches!(type_arguments[0], Type::Tuple(tuple) if tuple.elems.is_empty())
                {
                    return Err(syn::Error::new(
                        type_arguments[0].span(),
                        "Option<()> cannot be represented without collapsing Some(()) and None",
                    ));
                }
                if path_last == "Option" && is_option_type(type_arguments[0]) {
                    return Err(syn::Error::new(
                        type_arguments[0].span(),
                        "nested Option cannot be represented without collapsing Rust states",
                    ));
                }
                let nested = type_arguments
                    .iter()
                    .map(|argument| parse_value_type(argument, false, allow_unit_arguments))
                    .collect::<syn::Result<Vec<_>>>()?;
                let nested_names = nested
                    .iter()
                    .map(|value| value.name.as_str())
                    .collect::<Vec<_>>();
                let canonical = if path_last == "Option" {
                    format!("Option<{}>", nested_names[0])
                } else {
                    format!("Result<{}, {}>", nested_names[0], nested_names[1])
                };
                return Ok(ValueTypeInfo {
                    kind: if path_last == "Option" {
                        quote!(::ogma_embedding::ExportValueKind::Option)
                    } else {
                        quote!(::ogma_embedding::ExportValueKind::Result)
                    },
                    name: canonical,
                    arguments: nested,
                });
            }
            if path
                .path
                .segments
                .iter()
                .any(|segment| !matches!(&segment.arguments, syn::PathArguments::None))
            {
                return Err(syn::Error::new(
                    path.span(),
                    "generic and container types are not supported by the initial Ogma export profile",
                ));
            }
            let segments = path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>();
            let last = segments.last().map(String::as_str).unwrap_or_default();
            let (kind, name) = match last {
                "bool" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::Bool), "bool")
                }
                "i8" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::I8), "i8")
                }
                "i16" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::I16), "i16")
                }
                "i32" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::I32), "i32")
                }
                "i64" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::I64), "i64")
                }
                "u8" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::U8), "u8")
                }
                "u16" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::U16), "u16")
                }
                "u32" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::U32), "u32")
                }
                "u64" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::U64), "u64")
                }
                "f32" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::F32), "f32")
                }
                "f64" if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::F64), "f64")
                }
                "String"
                    if (segments.len() == 1 && segments[0] == "String")
                        || (segments.len() == 3
                            && segments[0] == "std"
                            && segments[1] == "string"
                            && segments[2] == "String")
                        || (segments.len() == 3
                            && segments[0] == "alloc"
                            && segments[1] == "string"
                            && segments[2] == "String") =>
                {
                    (quote!(::ogma_embedding::ExportValueKind::String), "String")
                }
                "()" if allow_unit && segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::Unit), "()")
                }
                _ if segments.len() == 1 => {
                    (quote!(::ogma_embedding::ExportValueKind::Object), last)
                }
                _ => {
                    return Err(syn::Error::new(
                        path.span(),
                        format!(
                            "unsupported Ogma export type '{}'; named exported structs/enums, primitives, String, Option<T> and Result<T, E> are supported",
                            quote!(#ty)
                        ),
                    ));
                }
            };
            Ok(ValueTypeInfo {
                kind,
                name: name.to_owned(),
                arguments: Vec::new(),
            })
        }
        _ => Err(syn::Error::new(
            ty.span(),
            format!(
                "unsupported Ogma export type '{}'; supported types are bool, i8-i64, u8-u64, f32, f64, String, Option<T>, Result<T, E> and elided &str inputs",
                quote!(#ty)
            ),
        )),
    }
}

fn validate_generics(generics: &syn::Generics, message: &str) -> syn::Result<()> {
    if generics.params.iter().any(|parameter| match parameter {
        GenericParam::Lifetime(_) | GenericParam::Type(_) | GenericParam::Const(_) => true,
    }) || generics.where_clause.is_some()
    {
        return Err(syn::Error::new(generics.span(), message));
    }
    Ok(())
}

struct FunctionInfo {
    parameters: Vec<(String, ValueTypeInfo)>,
    result: ValueTypeInfo,
    receiver: TokenStream2,
    signature: String,
    is_async: bool,
}

fn describe_signature(
    signature: &syn::Signature,
    allow_receiver: bool,
) -> syn::Result<FunctionInfo> {
    validate_generics(
        &signature.generics,
        "generic export functions and explicit lifetime parameters are not supported",
    )?;
    let is_async = signature.asyncness.is_some();
    if signature.unsafety.is_some() {
        return Err(syn::Error::new(
            signature.span(),
            "unsafe Rust functions cannot be exported",
        ));
    }
    if signature.constness.is_some() {
        return Err(syn::Error::new(
            signature.span(),
            "const Rust functions cannot be exported",
        ));
    }
    if signature.abi.is_some() {
        return Err(syn::Error::new(
            signature.span(),
            "extern functions cannot be exported through the safe Rust callback API",
        ));
    }
    if signature.variadic.is_some() {
        return Err(syn::Error::new(
            signature.span(),
            "variadic export functions are not supported",
        ));
    }
    if signature.inputs.len() > 4096 {
        return Err(syn::Error::new(
            signature.inputs.span(),
            "export functions cannot have more than 4096 inputs",
        ));
    }

    let mut parameters = Vec::new();
    let mut signature_types = Vec::new();
    let mut receiver = quote!(::ogma_embedding::ExportReceiver::None);

    for argument in &signature.inputs {
        match argument {
            FnArg::Receiver(argument) => {
                if !allow_receiver {
                    return Err(syn::Error::new(
                        argument.span(),
                        "self receivers are supported only on methods inside an inherent impl block",
                    ));
                }
                if argument.colon_token.is_some() || argument.reference.is_none() {
                    return Err(syn::Error::new(
                        argument.span(),
                        "exported methods must use &self or &mut self; by-value and typed receivers are not supported",
                    ));
                }
                let (_, lifetime) = argument.reference.as_ref().expect("reference receiver");
                if lifetime.is_some() {
                    return Err(syn::Error::new(
                        argument.span(),
                        "explicit receiver lifetimes are not supported",
                    ));
                }
                if argument.mutability.is_some() {
                    receiver = quote!(::ogma_embedding::ExportReceiver::Mutable);
                    signature_types.push("&mut Self".to_owned());
                } else {
                    receiver = quote!(::ogma_embedding::ExportReceiver::Shared);
                    signature_types.push("&Self".to_owned());
                }
            }
            FnArg::Typed(argument) => {
                let Pat::Ident(pattern) = argument.pat.as_ref() else {
                    return Err(syn::Error::new(
                        argument.pat.span(),
                        "export parameters must use simple identifier patterns",
                    ));
                };
                if pattern.by_ref.is_some() || pattern.subpat.is_some() {
                    return Err(syn::Error::new(
                        pattern.span(),
                        "ref and destructuring parameter patterns are not supported",
                    ));
                }
                let info = parse_value_type(&argument.ty, true, false)?;
                let name = pattern.ident.to_string();
                signature_types.push(info.name.clone());
                parameters.push((name, info));
            }
        }
    }

    let result = match &signature.output {
        ReturnType::Default => ValueTypeInfo {
            kind: quote!(::ogma_embedding::ExportValueKind::Unit),
            name: "()".to_owned(),
            arguments: Vec::new(),
        },
        ReturnType::Type(_, ty) => parse_value_type(ty, false, true)?,
    };
    let signature_text = format!(
        "{}fn({}) -> {}",
        if is_async { "async " } else { "" },
        signature_types.join(", "),
        result.name
    );

    Ok(FunctionInfo {
        parameters,
        result,
        receiver,
        signature: signature_text,
        is_async,
    })
}

fn export_descriptor(
    function_name: &syn::Ident,
    type_name: Option<&Type>,
    options: &ExportOptions,
    info: FunctionInfo,
) -> TokenStream2 {
    let parameter_descriptors = info.parameters.iter().map(|(name, value)| {
        let name = LitStr::new(name, Span::call_site());
        let value_type = value_type_descriptor_tokens(value);
        quote! {
            ::ogma_embedding::ExportParameterDescriptor {
                name: #name,
                value_type: #value_type,
            }
        }
    });
    let result_descriptor = value_type_descriptor_tokens(&info.result);
    let signature = LitStr::new(&info.signature, Span::call_site());
    let function_id = options.id.map(|id| quote!(#id)).unwrap_or_else(|| {
        if let Some(type_name) = type_name {
            quote!(::ogma_embedding::stable_export_id(concat!(
                module_path!(),
                "::",
                stringify!(#type_name),
                "::",
                stringify!(#function_name)
            )))
        } else {
            quote!(::ogma_embedding::stable_export_id(concat!(
                module_path!(),
                "::",
                stringify!(#function_name)
            )))
        }
    });
    let rust_path = if let Some(type_name) = type_name {
        quote!(concat!(
            module_path!(),
            "::",
            stringify!(#type_name),
            "::",
            stringify!(#function_name)
        ))
    } else {
        quote!(concat!(module_path!(), "::", stringify!(#function_name)))
    };
    let export_name = if let Some(name) = &options.name {
        if type_name.is_some() {
            quote!(concat!(#name, ".", stringify!(#function_name)))
        } else {
            quote!(#name)
        }
    } else if let Some(type_name) = type_name {
        quote!(concat!(
            stringify!(#type_name),
            ".",
            stringify!(#function_name)
        ))
    } else {
        quote!(stringify!(#function_name))
    };
    let required_capabilities = options.required_capabilities;
    let effects = options.effects
        | if info.is_async {
            EFFECT_MAY_SUSPEND
        } else {
            0
        };
    let receiver = info.receiver;

    quote! {
        ::ogma_embedding::ExportFunctionDescriptor {
            metadata_abi_major: ::ogma_embedding::EXPORT_METADATA_ABI_MAJOR,
            metadata_abi_minor: ::ogma_embedding::EXPORT_METADATA_ABI_MINOR,
            runtime_abi_major: ::ogma_embedding::ABI_VERSION,
            runtime_abi_minor: ::ogma_embedding::ABI_MINOR,
            function_id: #function_id,
            name: #export_name,
            rust_path: #rust_path,
            signature_id: ::ogma_embedding::stable_export_id(#signature),
            signature: #signature,
            parameters: &[#(#parameter_descriptors),*],
            result: #result_descriptor,
            receiver: #receiver,
            required_capabilities: #required_capabilities,
            effects: #effects,
        }
    }
}

fn canonical_container_arguments<'a>(ty: &'a Type, container: &str) -> Option<Vec<&'a Type>> {
    let Type::Path(path) = ty else {
        return None;
    };
    if path.qself.is_some() {
        return None;
    }
    let segments = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>();
    let allowed_path = (segments.len() == 1 && segments[0] == container)
        || (segments.len() == 3
            && matches!(segments[0].as_str(), "std" | "core")
            && ((container == "Option" && segments[1] == "option")
                || (container == "Result" && segments[1] == "result")));
    if !allowed_path || segments.last().map(String::as_str) != Some(container) {
        return None;
    }
    let arguments = match &path.path.segments.last()?.arguments {
        syn::PathArguments::AngleBracketed(arguments) => arguments,
        _ => return None,
    };
    arguments
        .args
        .iter()
        .map(|argument| match argument {
            syn::GenericArgument::Type(ty) => Some(ty),
            _ => None,
        })
        .collect()
}

fn adapter_leaf_supported(ty: &Type, allow_unit: bool) -> bool {
    if allow_unit && matches!(ty, Type::Tuple(tuple) if tuple.elems.is_empty()) {
        return true;
    }
    let Type::Path(path) = ty else {
        return false;
    };
    if path.qself.is_some()
        || path
            .path
            .segments
            .iter()
            .any(|segment| !matches!(&segment.arguments, syn::PathArguments::None))
    {
        return false;
    }
    let segments = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>();
    match segments.last().map(String::as_str).unwrap_or_default() {
        "bool" | "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" | "f32" | "f64" => {
            segments.len() == 1
        }
        "String" => {
            (segments.len() == 1 && segments[0] == "String")
                || (segments.len() == 3 && segments[0] == "std" && segments[1] == "string")
                || (segments.len() == 3 && segments[0] == "alloc" && segments[1] == "string")
        }
        _ => segments.len() == 1 && segments[0] != "String",
    }
}

fn adapter_input_supported(ty: &Type) -> bool {
    if adapter_leaf_supported(ty, true) {
        return true;
    }
    if let Some(arguments) = canonical_container_arguments(ty, "Option") {
        return arguments.len() == 1 && adapter_input_supported(arguments[0]);
    }
    if let Some(arguments) = canonical_container_arguments(ty, "Result") {
        return arguments.len() == 2
            && (adapter_leaf_supported(arguments[0], true)
                || adapter_input_supported(arguments[0]))
            && (adapter_leaf_supported(arguments[1], true)
                || adapter_input_supported(arguments[1]));
    }
    false
}

fn adapter_output_supported(ty: &Type) -> bool {
    if adapter_leaf_supported(ty, true) {
        return true;
    }
    if let Some(arguments) = canonical_container_arguments(ty, "Option") {
        return arguments.len() == 1 && adapter_output_supported(arguments[0]);
    }
    if let Some(arguments) = canonical_container_arguments(ty, "Result") {
        return arguments.len() == 2
            && adapter_output_supported(arguments[0])
            && adapter_output_supported(arguments[1]);
    }
    false
}

fn generated_binding_factory(
    signature: &syn::Signature,
    descriptor: TokenStream2,
    function: TokenStream2,
) -> syn::Result<Option<TokenStream2>> {
    if signature
        .inputs
        .iter()
        .any(|argument| matches!(argument, FnArg::Receiver(_)))
    {
        return Ok(None);
    }
    let arity = signature.inputs.len();
    if arity > 16 {
        return Err(syn::Error::new(
            signature.inputs.span(),
            "automatic Ogma host adapters support at most 16 arguments",
        ));
    }
    for argument in &signature.inputs {
        let FnArg::Typed(argument) = argument else {
            continue;
        };
        if !adapter_input_supported(&argument.ty) {
            return Err(syn::Error::new(
                argument.ty.span(),
                "automatic Ogma adapters support primitives, safe-integer i64/u64, String, exported record types and Option<T>; borrowed references and unsupported aliases are not exportable",
            ));
        }
    }

    let fallible = match &signature.output {
        ReturnType::Default => false,
        ReturnType::Type(_, ty) => {
            if let Some(arguments) = canonical_container_arguments(ty, "Result") {
                if arguments.len() != 2
                    || !adapter_output_supported(arguments[0])
                    || !adapter_output_supported(arguments[1])
                {
                    return Err(syn::Error::new(
                        ty.span(),
                        "automatic Result adapters require supported Ok and Err values",
                    ));
                }
                true
            } else if adapter_output_supported(ty) {
                false
            } else {
                return Err(syn::Error::new(
                    ty.span(),
                    "automatic Ogma adapters support unit, primitives, safe-integer i64/u64, String, exported records, Option<T> and Result<T, E> results",
                ));
            }
        }
    };

    let factory = match (signature.asyncness.is_some(), fallible) {
        (false, false) => format_ident!("from_fn{}", arity),
        (false, true) => format_ident!("from_fn{}_result", arity),
        (true, false) => format_ident!("from_async_fn{}", arity),
        (true, true) => format_ident!("from_async_fn{}_result", arity),
    };
    Ok(Some(quote! {
        ::ogma_embedding::ExportFunctionBinding::#factory(#descriptor, #function)
    }))
}

fn expand_function(function: ItemFn, options: ExportOptions) -> syn::Result<TokenStream2> {
    validate_options(&options)?;
    if !matches!(&function.vis, Visibility::Public(_)) {
        return Err(syn::Error::new(
            function.vis.span(),
            "exported free functions must be declared pub",
        ));
    }
    let info = describe_signature(&function.sig, false)?;
    let conditional = conditional_attributes(&function.attrs)?;
    let function_name = &function.sig.ident;
    let descriptor = export_descriptor(function_name, None, &options, info);
    let descriptor_name = format_ident!("__OGMA_EXPORT_{}", function_name);
    let binding_name = format_ident!("__OGMA_BINDING_{}", function_name);
    let binding_factory = generated_binding_factory(
        &function.sig,
        quote!(&#descriptor_name),
        quote!(#function_name),
    )?
    .expect("free function adapters have no receiver");

    Ok(quote! {
        #function

        #(#conditional)*
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #descriptor_name: ::ogma_embedding::ExportFunctionDescriptor = #descriptor;

        #(#conditional)*
        #[doc = "Creates the checked host adapter generated for this Rust function."]
        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub fn #binding_name() -> ::ogma_embedding::ExportFunctionBinding {
            #binding_factory
        }
    })
}

fn expand_impl(implementation: ItemImpl, options: ExportOptions) -> syn::Result<TokenStream2> {
    validate_options(&options)?;
    if implementation.trait_.is_some() || implementation.unsafety.is_some() {
        return Err(syn::Error::new(
            implementation.span(),
            "ogma_export requires a safe inherent impl block; trait and unsafe impls are not supported",
        ));
    }
    validate_generics(
        &implementation.generics,
        "generic exported impl blocks are not supported",
    )?;
    let syn::Type::Path(self_type) = implementation.self_ty.as_ref() else {
        return Err(syn::Error::new(
            implementation.self_ty.span(),
            "exported impl blocks require a concrete named type",
        ));
    };
    if self_type.qself.is_some()
        || self_type
            .path
            .segments
            .iter()
            .any(|segment| !matches!(&segment.arguments, syn::PathArguments::None))
    {
        return Err(syn::Error::new(
            implementation.self_ty.span(),
            "generic and qualified self types are not supported in exported impl blocks",
        ));
    }
    let method_type = implementation.self_ty.as_ref().clone();
    let impl_conditional = conditional_attributes(&implementation.attrs)?;

    let mut descriptors = Vec::new();
    let mut binding_factories = Vec::new();
    let mut exported_count = 0usize;
    for item in &implementation.items {
        let ImplItem::Fn(method) = item else {
            continue;
        };
        if !matches!(&method.vis, Visibility::Public(_)) {
            continue;
        }
        let info = describe_signature(&method.sig, true)?;
        let method_conditional = conditional_attributes(&method.attrs)?;
        let method_options = options.clone();
        if method_options.id.is_some() && implementation.items.iter().filter(|item| matches!(item, ImplItem::Fn(function) if matches!(&function.vis, Visibility::Public(_)))).count() != 1 {
            return Err(syn::Error::new(
                method.sig.ident.span(),
                "an explicit id on an impl block is valid only when it exports exactly one public method",
            ));
        }
        if let Some(base) = &method_options.name {
            let full_name_length = base.value().len() + 1 + method.sig.ident.to_string().len();
            if full_name_length > MAX_EXPORT_NAME_BYTES {
                return Err(syn::Error::new(
                    base.span(),
                    "the expanded method export name exceeds the 128-byte host name limit",
                ));
            }
        }
        let method_name = &method.sig.ident;
        let descriptor = export_descriptor(method_name, Some(&method_type), &method_options, info);
        let descriptor_name = format_ident!("__OGMA_EXPORT_{}", method_name.to_string());
        descriptors.push(quote! {
            #(#method_conditional)*
            #[doc(hidden)]
            #[allow(non_upper_case_globals)]
            pub const #descriptor_name: ::ogma_embedding::ExportFunctionDescriptor = #descriptor;
        });
        if let Some(binding_factory) = generated_binding_factory(
            &method.sig,
            quote!(&Self::#descriptor_name),
            quote!(Self::#method_name),
        )? {
            let binding_name = format_ident!("__OGMA_BINDING_{}", method_name);
            binding_factories.push(quote! {
                #(#method_conditional)*
                #[doc = "Creates the checked host adapter generated for this Rust function."]
                #[doc(hidden)]
                #[allow(non_snake_case)]
                pub fn #binding_name() -> ::ogma_embedding::ExportFunctionBinding {
                    #binding_factory
                }
            });
        }
        exported_count += 1;
    }

    if exported_count == 0 {
        return Err(syn::Error::new(
            implementation.span(),
            "ogma_export impl block must contain at least one public method",
        ));
    }

    Ok(quote! {
        #implementation

        #(#impl_conditional)*
        impl #method_type {
            #(#descriptors)*
            #(#binding_factories)*
        }
    })
}
