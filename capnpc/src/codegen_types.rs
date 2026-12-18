// Copyright (c) 2013-2015 Sandstorm Development Group, Inc. and contributors
// Licensed under the MIT License:
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
// THE SOFTWARE.

use crate::codegen::{GeneratorContext, fmt};
use capnp::Error;
use capnp::schema_capnp::{brand, node, type_};
use std::collections::{HashMap, HashSet};

#[derive(Copy, Clone, PartialEq)]
pub enum Leaf {
    Reader(&'static str),
    Builder(&'static str),
    Owned,
    Client,
    Server,
    ServerDispatch,
    Pipeline,
    GetType,
}

impl ::std::fmt::Display for Leaf {
    fn fmt(&self, fmt: &mut ::std::fmt::Formatter) -> Result<(), ::std::fmt::Error> {
        match *self {
            Self::Reader(lt) => write!(fmt, "Reader<{lt}>"),
            Self::Builder(lt) => write!(fmt, "Builder<{lt}>"),
            Self::Owned => fmt.write_str("Owned"),
            Self::Client => fmt.write_str("Client"),
            Self::Server => fmt.write_str("Server"),
            Self::ServerDispatch => fmt.write_str("ServerDispatch"),
            Self::Pipeline => fmt.write_str("Pipeline"),
            Self::GetType => fmt.write_str("get_type"),
        }
    }
}

impl Leaf {
    fn with_args(self, args: &str) -> String {
        if args.is_empty() {
            return self.to_string();
        }
        match self {
            Self::Reader(lt) => format!("Reader<{lt},{args}>"),
            Self::Builder(lt) => format!("Builder<{lt},{args}>"),
            _ => format!("{self}<{args}>"),
        }
    }
}

pub struct TypeParameterTexts {
    pub expanded_list: Vec<String>,
    pub params: String,
    pub where_clause: String,
    pub pipeline_where_clause: String,
    pub phantom_data_value: String,
    pub phantom_data_type: String,
}

impl TypeParameterTexts {
    // Alias parameters follow declaration order, regardless of the order of use.
    pub(crate) fn used_by(&self, used_params: &HashSet<&str>) -> String {
        self.expanded_list
            .iter()
            .map(String::as_str)
            .filter(|name| used_params.contains(name))
            .collect::<Vec<_>>()
            .join(",")
    }

    pub(crate) fn bracketed(&self) -> String {
        if self.params.is_empty() {
            String::new()
        } else {
            format!("<{}>", self.params)
        }
    }

    pub(crate) fn turbofish(&self) -> String {
        if self.params.is_empty() {
            String::new()
        } else {
            format!("::<{}>", self.params)
        }
    }
}

// this is a collection of helpers acting on a "Node" (most of them are Type definitions)
pub trait RustNodeInfo {
    fn parameters_texts(&self, ctx: &GeneratorContext) -> TypeParameterTexts;
}

// this is a collection of helpers acting on a "Type" (someplace where a Type is used, not defined)
pub trait RustTypeInfo {
    fn is_prim(&self) -> Result<bool, Error>;
    fn is_pointer(&self) -> Result<bool, Error>;
    fn is_parameter(&self) -> Result<bool, Error>;
    fn is_branded(&self) -> Result<bool, Error>;
    fn type_string(&self, ctx: &GeneratorContext, module: Leaf) -> Result<String, Error>;
}

impl RustNodeInfo for node::Reader<'_> {
    fn parameters_texts(&self, ctx: &GeneratorContext) -> TypeParameterTexts {
        if self.get_is_generic() {
            let params = get_type_parameters(ctx, self.get_id());
            let type_parameters = params.join(",");
            let bounds = params
                .iter()
                .map(|param| fmt!(ctx, "{param}: {capnp}::traits::Owned + 'static"))
                .collect::<Vec<_>>()
                .join(", ");
            let pipeline_bounds = params.iter().map(|param| {
                fmt!(ctx, "{param}: {capnp}::traits::Pipelined, <{param} as {capnp}::traits::Pipelined>::Pipeline: {capnp}::capability::FromTypelessPipeline")
            }).collect::<Vec<_>>().join(", ");
            let phantom_data_type = if params.len() == 1 {
                // omit parens to avoid linter error
                format!("_phantom: ::core::marker::PhantomData<{type_parameters}>")
            } else {
                format!("_phantom: ::core::marker::PhantomData<({type_parameters})>")
            };
            let phantom_data_value = "_phantom: ::core::marker::PhantomData,".to_string();

            TypeParameterTexts {
                expanded_list: params,
                params: type_parameters,
                where_clause: format!("where {bounds} "),
                pipeline_where_clause: format!("where {pipeline_bounds} "),
                phantom_data_type,
                phantom_data_value,
            }
        } else {
            TypeParameterTexts {
                expanded_list: vec![],
                params: "".to_string(),
                where_clause: "".to_string(),
                pipeline_where_clause: "".to_string(),
                phantom_data_type: "".to_string(),
                phantom_data_value: "".to_string(),
            }
        }
    }
}

// Rust forbids unused type parameters on aliases. Record parameter references as
// we render the right-hand side, including those nested in lists and brands.
pub(crate) struct TypeRenderer<'a, 'b> {
    pub(crate) ctx: &'a GeneratorContext<'b>,
    pub(crate) used_params: HashSet<&'b str>,
}

impl<'a, 'b> TypeRenderer<'a, 'b> {
    pub(crate) fn new(ctx: &'a GeneratorContext<'b>) -> Self {
        Self {
            ctx,
            used_params: HashSet::new(),
        }
    }

    pub(crate) fn type_string(
        &mut self,
        typ: type_::Reader,
        module: Leaf,
    ) -> capnp::Result<String> {
        let ctx = self.ctx;
        match typ.which()? {
            type_::Void(()) => Ok("()".to_string()),
            type_::Bool(()) => Ok("bool".to_string()),
            type_::Int8(()) => Ok("i8".to_string()),
            type_::Int16(()) => Ok("i16".to_string()),
            type_::Int32(()) => Ok("i32".to_string()),
            type_::Int64(()) => Ok("i64".to_string()),
            type_::Uint8(()) => Ok("u8".to_string()),
            type_::Uint16(()) => Ok("u16".to_string()),
            type_::Uint32(()) => Ok("u32".to_string()),
            type_::Uint64(()) => Ok("u64".to_string()),
            type_::Float32(()) => Ok("f32".to_string()),
            type_::Float64(()) => Ok("f64".to_string()),
            type_::Text(()) => Ok(fmt!(ctx, "{capnp}::text::{module}")),
            type_::Data(()) => Ok(fmt!(ctx, "{capnp}::data::{module}")),
            type_::Struct(st) => self.branded_type(
                st.get_type_id(),
                st.get_brand()?,
                module,
                &ctx.get_qualified_module(st.get_type_id()),
            ),
            type_::Interface(interface) => self.branded_type(
                interface.get_type_id(),
                interface.get_brand()?,
                module,
                &ctx.get_qualified_module(interface.get_type_id()),
            ),
            type_::List(list) => {
                let element = list.get_element_type()?;
                let (list_module, inner) = match element.which()? {
                    type_::Struct(_) => ("struct_list", Leaf::Owned),
                    type_::Enum(_) => ("enum_list", Leaf::Owned),
                    type_::List(_) => ("list_list", Leaf::Owned),
                    type_::Interface(_) => ("capability_list", Leaf::Client),
                    type_::Text(()) => return Ok(fmt!(ctx, "{capnp}::text_list::{module}")),
                    type_::Data(()) => return Ok(fmt!(ctx, "{capnp}::data_list::{module}")),
                    type_::AnyPointer(_) => {
                        return Err(Error::failed("List(AnyPointer) is unsupported".to_string()));
                    }
                    _ => ("primitive_list", Leaf::Owned),
                };
                let inner = self.type_string(element, inner)?;
                let list = match module {
                    Leaf::Reader("") => format!("Reader<{inner}>"),
                    Leaf::Builder("") => format!("Builder<{inner}>"),
                    _ => module.with_args(&inner),
                };
                Ok(fmt!(ctx, "{capnp}::{list_module}::{list}"))
            }
            type_::Enum(en) => Ok(ctx.get_qualified_module(en.get_type_id())),
            type_::AnyPointer(pointer) => match pointer.which()? {
                type_::any_pointer::Parameter(def) => {
                    let the_struct = &ctx.node_map[&def.get_scope_id()];
                    let parameters = the_struct.get_parameters()?;
                    let parameter = parameters.get(u32::from(def.get_parameter_index()));
                    let parameter_name = parameter.get_name()?.to_str()?;
                    self.used_params.insert(parameter_name);
                    match module {
                        Leaf::Owned => Ok(parameter_name.to_string()),
                        Leaf::Reader(_) | Leaf::Builder(_) => Ok(fmt!(
                            ctx,
                            "<{parameter_name} as {capnp}::traits::Owned>::{module}"
                        )),
                        Leaf::Pipeline => Ok(fmt!(
                            ctx,
                            "<{parameter_name} as {capnp}::traits::Pipelined>::Pipeline"
                        )),
                        _ => Err(Error::unimplemented(
                            "unimplemented any_pointer leaf".to_string(),
                        )),
                    }
                }
                _ => Ok(fmt!(ctx, "{capnp}::any_pointer::{module}")),
            },
        }
    }

    pub(crate) fn group_type(&mut self, id: u64, leaf: Leaf) -> capnp::Result<String> {
        // A group inherits every parameter, even those unused by its fields.
        let params = type_parameters(self.ctx, id)?;
        self.used_params.extend(&params);
        Ok(format!(
            "{}::{}",
            self.ctx.get_qualified_module(id),
            leaf.with_args(&params.join(","))
        ))
    }

    pub(crate) fn branded_type(
        &mut self,
        id: u64,
        brand: brand::Reader,
        leaf: Leaf,
        module: &str,
    ) -> capnp::Result<String> {
        let ctx = self.ctx;
        let bindings: HashMap<_, _> = brand
            .get_scopes()?
            .iter()
            .map(|scope| (scope.get_scope_id(), scope))
            .collect();
        let mut args = Vec::new();
        for scope in scopes(ctx, id) {
            let params = scope.get_parameters()?;
            let Some(binding) = bindings.get(&scope.get_id()) else {
                for _ in params {
                    args.push(fmt!(ctx, "{capnp}::any_pointer::Owned"));
                }
                continue;
            };
            match binding.which()? {
                brand::scope::Inherit(()) => {
                    for param in params {
                        let name = param.get_name()?.to_str()?;
                        self.used_params.insert(name);
                        args.push(name.to_owned());
                    }
                }
                brand::scope::Bind(bindings) => {
                    let bindings = bindings?;
                    assert_eq!(bindings.len(), params.len());
                    for binding in bindings {
                        args.push(match binding.which()? {
                            brand::binding::Unbound(()) => fmt!(ctx, "{capnp}::any_pointer::Owned"),
                            brand::binding::Type(t) => self.type_string(t?, Leaf::Owned)?,
                        });
                    }
                }
            }
        }

        // These two paths are used in expressions and need a turbofish.
        let args = args.join(",");
        let path = match leaf {
            Leaf::ServerDispatch if args.is_empty() => format!("{leaf}::<_T>"),
            Leaf::ServerDispatch => format!("{leaf}::<_T,{args}>"),
            Leaf::GetType if args.is_empty() => format!("{leaf}::"),
            Leaf::GetType => format!("{leaf}::<{args}>"),
            _ => leaf.with_args(&args),
        };
        Ok(format!("{module}::{path}"))
    }
}

impl RustTypeInfo for type_::Reader<'_> {
    fn type_string(&self, ctx: &GeneratorContext, module: Leaf) -> Result<String, Error> {
        TypeRenderer::new(ctx).type_string(*self, module)
    }

    fn is_parameter(&self) -> Result<bool, Error> {
        match self.which()? {
            type_::AnyPointer(pointer) => match pointer.which()? {
                type_::any_pointer::Parameter(_) => Ok(true),
                _ => Ok(false),
            },
            _ => Ok(false),
        }
    }

    fn is_branded(&self) -> Result<bool, Error> {
        match self.which()? {
            type_::Struct(st) => {
                let brand = st.get_brand()?;
                let scopes = brand.get_scopes()?;
                Ok(!scopes.is_empty())
            }
            _ => Ok(false),
        }
    }

    #[inline(always)]
    fn is_prim(&self) -> Result<bool, Error> {
        match self.which()? {
            type_::Int8(())
            | type_::Int16(())
            | type_::Int32(())
            | type_::Int64(())
            | type_::Uint8(())
            | type_::Uint16(())
            | type_::Uint32(())
            | type_::Uint64(())
            | type_::Float32(())
            | type_::Float64(())
            | type_::Void(())
            | type_::Bool(()) => Ok(true),
            _ => Ok(false),
        }
    }

    #[inline(always)]
    fn is_pointer(&self) -> Result<bool, Error> {
        Ok(matches!(
            self.which()?,
            type_::Text(())
                | type_::Data(())
                | type_::List(_)
                | type_::Struct(_)
                | type_::Interface(_)
                | type_::AnyPointer(_)
        ))
    }
}

pub fn do_branding(
    ctx: &GeneratorContext,
    node_id: u64,
    brand: brand::Reader,
    leaf: Leaf,
    the_mod: &str,
) -> Result<String, Error> {
    TypeRenderer::new(ctx).branded_type(node_id, brand, leaf, the_mod)
}

// Walk the enclosing scopes in Rust's type argument order, outermost first.
// node_parents also accounts for implicit method params and results structs.
fn scopes<'a>(ctx: &GeneratorContext<'a>, mut id: u64) -> impl Iterator<Item = node::Reader<'a>> {
    let mut nodes = Vec::new();
    loop {
        nodes.push(ctx.node_map[&id]);
        match ctx.node_parents.get(&id).copied() {
            Some(0) | None => break,
            Some(parent) => id = parent,
        }
    }
    nodes.into_iter().rev()
}

fn type_parameters<'a>(ctx: &GeneratorContext<'a>, node_id: u64) -> capnp::Result<Vec<&'a str>> {
    let mut params = Vec::new();
    for scope in scopes(ctx, node_id) {
        for param in scope.get_parameters()? {
            params.push(param.get_name()?.to_str()?);
        }
    }
    Ok(params)
}

pub fn get_type_parameters(ctx: &GeneratorContext, node_id: u64) -> Vec<String> {
    type_parameters(ctx, node_id)
        .unwrap()
        .into_iter()
        .map(str::to_owned)
        .collect()
}
