// Copyright (c) The Move Contributors SPDX-License-Identifier: Apache-2.0

use crate::ast::{self, Datatype, Enum, Exp, Function, Struct, Type, Variant, source_identifier};

use move_binary_format::{
    file_format::{AbilitySet, DatatypeTyParameter, Visibility},
    normalized::{Constant, Signature},
};
use move_core_types::runtime_value::MoveValue as Value;
use move_model_2::{model, source_kind::SourceKind, summary};
use move_stackless_bytecode_2::ast::{DataOp, PrimitiveOp};
use move_symbol_pool::Symbol;
use pretty_simple::{Doc, Doc as D, ToDoc};

use indexmap::IndexMap;

// -------------------------------------------------------------------------------------------------
// Render Context
// -------------------------------------------------------------------------------------------------

struct Context {
    legacy: bool,
    constant_table: IndexMap<*const Constant<Symbol>, String>,
    mutable_locals: std::collections::BTreeSet<String>,
    variant_fields: std::collections::BTreeSet<(String, Symbol)>,
}

/// Bytecode retains field/function names from older editions. Escape keyword
/// collisions instead of renaming fields or changing callable function symbols.
/// Keep this list aligned with move-compiler's parser/lexer.rs get_name_token.
fn identifier_doc(name: &str) -> Doc {
    D::text(source_identifier(name))
}

impl Context {
    fn binding(&self, name: &str) -> Doc {
        if !self.legacy && self.mutable_locals.contains(name) {
            D::text(format!("mut {name}"))
        } else { D::text(name) }
    }
    fn get_constant(&self, c: &Constant<Symbol>) -> Doc {
        let key = c as *const _;
        match self.constant_table.get(&key) {
            Some(name) => D::text(name),
            None => D::text(format!("/* unknown constant {:p} */", key)),
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Render Functions
// -------------------------------------------------------------------------------------------------

pub fn module<S: SourceKind>(
    model: &model::Model<S>,
    pkg_name: &str,
    model_mod: model::Module<'_, S>,
    module: &ast::Module,
) -> anyhow::Result<Doc> {
    module_with_edition(model, pkg_name, model_mod, module, false)
}

pub fn legacy_module<S: SourceKind>(
    model: &model::Model<S>, pkg_name: &str, model_mod: model::Module<'_, S>, module: &ast::Module,
) -> anyhow::Result<Option<Doc>> {
    let mut module = module.clone();
    for f in module.functions.values_mut() {
        let Some(code) = crate::legacy_control_flow::lower(&f.code) else { return Ok(None); };
        f.code = code;
    }
    if !module.enums.is_empty() || !module.functions.values().all(|f| legacy_expression(&f.code)) {
        return Ok(None);
    }
    module_with_edition(model, pkg_name, model_mod, &module, true).map(Some)
}

fn legacy_expression(e: &Exp) -> bool {
    match e {
        Exp::Switch(..) | Exp::Match(..) | Exp::MatchLit(..) | Exp::UnpackVariant(..)
        | Exp::Unstructured(..) | Exp::Break(Some(_)) | Exp::Continue(Some(_))
        | Exp::Loop(Some(_), _) | Exp::While(Some(_), _, _) => false,
        Exp::Data { op: DataOp::PackVariant(_), .. } => false,
        Exp::Loop(None, e) | Exp::Block(_, e) | Exp::Assign(_, e) | Exp::LetBind(_, e)
        | Exp::Abort(e) | Exp::Borrow(_, e) | Exp::Unpack(_, _, e) => legacy_expression(e),
        Exp::VecUnpack(names, e) => names.is_empty() && legacy_expression(e),
        Exp::Seq(es) | Exp::Return(es) | Exp::Call(_, es) | Exp::Primitive { args: es, .. }
        | Exp::Data { args: es, .. } => es.iter().all(legacy_expression),
        Exp::While(None, c, b) => legacy_expression(c) && legacy_expression(b),
        Exp::IfElse(c, a, b) => legacy_expression(c) && legacy_expression(a)
            && b.as_ref().as_ref().is_none_or(legacy_expression),
        Exp::Break(None) | Exp::Continue(None) | Exp::Declare(_) | Exp::Value(_)
        | Exp::Variable(_) | Exp::Constant(_) => true,
    }
}

fn module_with_edition<S: SourceKind>(
    model: &model::Model<S>, pkg_name: &str, model_mod: model::Module<'_, S>,
    module: &ast::Module, legacy: bool,
) -> anyhow::Result<Doc> {
    // We have no good way to identify constants: in the model, they return the information held in
    // their definition RC, plus their module and actual bytes. We need a way to compare these to
    // the constants we find in the bytecode so we can link them up.
    // We do have one option: we can write down the actual in-memory pointer of the constant
    // definition RC, and use that as a key. This is not ideal, but it should be stable enough for
    // our purposes here.
    let constant_table: IndexMap<
        *const move_model_2::normalized::Constant,
        (String, model::CompiledConstant<S>),
    > = model_mod
        .compiled_constants()
        .enumerate()
        .map(|(ndx, c)| (c.compiled() as *const _, (format!("C{ndx}"), c)))
        .collect();

    let context = {
        let constant_table: IndexMap<*const Constant<Symbol>, String> = constant_table
            .iter()
            .map(|(k, (name, _))| (*k, name.clone()))
            .collect();

        Context {
            legacy,
            constant_table,
            mutable_locals: Default::default(),
            variant_fields: module.enums.values().flat_map(|e| e.variants.iter()
                .filter(|v| !v.fields.is_empty()).map(|v| (e.name.to_string(), v.name))).collect(),
        }
    };

    let crate::ast::Module {
        name,
        structs,
        enums,
        functions,
        uses,
        type_uses,
    } = module;

    let mut doc = D::text("// Auto-generated by Move decompiler")
        .concat(D::line())
        .concat(D::line());

    // Vector instructions are represented as natives in bytecode. These compiler
    // attributes restore their language-level meaning, only for canonical std.
    let is_std_vector = pkg_name.trim_start_matches("0x").trim_start_matches('0') == "1"
        && name.as_str() == "vector";
    if is_std_vector {
        doc = doc.concat(D::text("#[defines_primitive(vector)]")).concat(D::line());
    }
    doc = doc
        .concat(D::text("module"))
        .concat_space(D::text(pkg_name))
        .concat(D::text("::"))
        .concat(identifier_doc(name.as_str()))
        .concat(D::text(if legacy { " {" } else { ";" }))
        .concat(D::line())
        .concat(D::line());

    // Friend declarations are part of bytecode access control. Do not broaden
    // public(friend) to public(package) just to satisfy a newer compiler.
    for friend in &model_mod.compiled().friends {
        doc = doc.concat(D::text(format!("friend {};", ast::ModuleRef::Qualified(*friend)))).concat(D::line());
    }

    if !uses.is_empty() || !type_uses.is_empty() {
        doc = doc
            .concat(D::text("// -- uses -- "))
            .concat(D::line())
            .concat(D::line());
        for (mid, alias) in uses {
            let path = ast::ModuleRef::Qualified(*mid);
            let line = if *alias == mid.name {
                format!("use {path};")
            } else {
                format!("use {path} as {};", source_identifier(alias.as_str()))
            };
            doc = doc.concat(D::text(line)).concat(D::line());
        }
        for ((mid, type_name), alias) in type_uses {
            let path = ast::TypeRef::Qualified(ast::ModuleRef::Qualified(*mid), *type_name);
            let line = if alias == type_name {
                format!("use {path};")
            } else {
                format!("use {path} as {};", source_identifier(alias.as_str()))
            };
            doc = doc.concat(D::text(line)).concat(D::line());
        }
        doc = doc.concat(D::line());
    }

    if !structs.is_empty() {
        doc = doc
            .concat(D::text("// -- structs -- "))
            .concat(D::line())
            .concat(D::line());

        let structs_doc = {
            let mut doc = D::nil();
            for s in structs.values() {
                doc = doc
                    .concat(struct_doc(s, legacy))
                    .concat(D::line())
                    .concat(D::line());
            }
            doc
        };
        doc = doc.concat(structs_doc);
    }

    if !enums.is_empty() {
        doc = doc
            .concat(D::text("// -- enums -- "))
            .concat(D::line())
            .concat(D::line());

        let enums_doc = {
            let mut doc = D::nil();
            for e in enums.values() {
                doc = doc.concat(enum_doc(e)).concat(D::line()).concat(D::line());
            }
            doc
        };
        doc = doc.concat(enums_doc);
    }

    if !constant_table.is_empty() {
        doc = doc
            .concat(D::text("// -- constants -- "))
            .concat(D::line())
            .concat(D::line());

        let constants = {
            let summary_context = summary::Context::new(model);

            let mut doc = D::nil();
            for (_, (name, constant)) in constant_table.iter() {
                let const_ = constant.compiled();
                let c_doc = D::text(format!("const {name}"))
                    .concat(D::text(":"))
                    .concat_space(
                        summary::Type::from_normalized(&summary_context, &const_.type_).to_doc(),
                    )
                    .group()
                    .concat_space(D::text("="))
                    .concat_space(value(constant.value()))
                    .concat(D::text(";"));
                doc = doc.concat(c_doc).concat(D::line()).concat(D::line());
            }
            doc
        };
        doc = doc.concat(constants);
    }

    if !functions.is_empty() {
        doc = doc
            .concat(D::text("// -- functions -- "))
            .concat(D::line())
            .concat(D::line());

        let functions_doc = {
            let mut doc = D::nil();
            // The AST map is keyed by name. Replaying the definition table avoids
            // renumbering functions and the pools populated in declaration order.
            let definitions = &model_mod.compiled().functions;
            anyhow::ensure!(definitions.len() == functions.len(), "Function table size changed");
            for name in definitions.keys() {
                let fun = functions.get(name)
                    .ok_or_else(|| anyhow::anyhow!("Missing function {name}"))?;
                if is_std_vector && fun.is_native {
                    if matches!(fun.name.as_str(), "borrow" | "borrow_mut") {
                        doc = doc.concat(D::text("#[syntax(index)]")).concat(D::line());
                    }
                    if matches!(fun.name.as_str(), "empty" | "length" | "borrow" | "borrow_mut" | "push_back" | "pop_back" | "destroy_empty" | "swap") {
                        doc = doc.concat(D::text("#[bytecode_instruction]")).concat(D::line());
                    }
                }
                let f_doc = function(&context, fun);
                doc = doc.concat(f_doc).concat(D::line()).concat(D::line());
            }
            doc
        };
        doc = doc.concat(functions_doc);
    }

    if legacy { doc = doc.concat(D::text("}")).concat(D::line()); }
    Ok(doc)
}

/// Move 2024 requires explicit mutable bindings. Collect from AST operations,
/// never from source-text replacement, so literals and call order are untouched.
fn collect_mutable_locals(e: &Exp, out: &mut std::collections::BTreeSet<String>) {
    match e {
        Exp::Assign(names, rhs) => {
            out.extend(names.iter().cloned());
            collect_mutable_locals(rhs, out);
        }
        Exp::Borrow(mutable, rhs) => {
            if *mutable {
                if let Exp::Variable(name) = rhs.as_ref() { out.insert(name.clone()); }
            }
            collect_mutable_locals(rhs, out);
        }
        Exp::Loop(_, e) | Exp::LetBind(_, e) | Exp::Abort(e) | Exp::Block(_, e)
        | Exp::Unpack(_, _, e) | Exp::UnpackVariant(_, _, _, e) | Exp::VecUnpack(_, e) => collect_mutable_locals(e, out),
        Exp::Seq(es) | Exp::Return(es) | Exp::Call(_, es)
        | Exp::Primitive { args: es, .. } | Exp::Data { args: es, .. } => {
            for e in es { collect_mutable_locals(e, out); }
        }
        Exp::While(_, c, b) => { collect_mutable_locals(c, out); collect_mutable_locals(b, out); }
        Exp::IfElse(c, t, a) => {
            collect_mutable_locals(c, out); collect_mutable_locals(t, out);
            if let Some(a) = a.as_ref() { collect_mutable_locals(a, out); }
        }
        Exp::Switch(c, _, arms) => {
            collect_mutable_locals(c, out);
            for (_, a) in arms { collect_mutable_locals(a, out); }
        }
        Exp::Match(c, _, arms) => {
            collect_mutable_locals(c, out);
            for (_, _, a) in arms { collect_mutable_locals(a, out); }
        }
        Exp::MatchLit(c, arms) => {
            collect_mutable_locals(c, out);
            for (_, a) in arms { collect_mutable_locals(a, out); }
        }
        Exp::Unstructured(nodes) => {
            for n in nodes {
                if let ast::UnstructuredNode::Labeled(_, b) | ast::UnstructuredNode::Statement(b) = n {
                    collect_mutable_locals(b, out);
                }
            }
        }
        Exp::Break(_) | Exp::Continue(_) | Exp::Declare(_) | Exp::Value(_)
        | Exp::Variable(_) | Exp::Constant(_) => {}
    }
}

fn function(context: &Context, fun: &Function) -> Doc {
    let mut mutable_locals = Default::default();
    collect_mutable_locals(&fun.code, &mut mutable_locals);
    let function_context = Context {
        legacy: context.legacy,
        constant_table: context.constant_table.clone(),
        mutable_locals,
        variant_fields: context.variant_fields.clone(),
    };
    let context = &function_context;
    let header = fun_header_doc(context, fun);
    if fun.is_native {
        return D::text("native ").concat(header).concat(D::text(";"));
    }
    let code = &fun.code;

    // Notice for input blocks the structurer received but never emitted. Prepending it
    // inside the function braces puts the warning right above the recovered source so a
    // reader of the decompiled file can't miss it.
    let unstructured_notice: Option<Doc> = if fun.unstructured_blocks.is_empty() {
        None
    } else {
        let ids = fun
            .unstructured_blocks
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Some(D::text(format!(
            "// Did not structure and emit blocks {ids}"
        )))
    };

    // Three cases for the body to avoid double-bracing:
    // - empty Seq (e.g., from a refined-away trailing `return`) -> just `{}`
    // - non-empty Seq, or a `Block` wrapping one -> already renders as `{ ... }` via the
    //   Block-aware `exp` path
    // - any other Exp -> wrap in our own braces
    let inner = peek_block(code);
    match (inner, unstructured_notice) {
        // No notice: keep the existing fast paths so the rendering is bit-identical to
        // before for cleanly-structured functions.
        (Exp::Seq(seq), None) if seq.is_empty() => header.concat_space(Doc::text("{}")),
        (Exp::Seq(_), None) => header.concat_space(exp(context, code)),
        (_, None) => header
            .concat_space(Doc::text("{"))
            .concat(Doc::nest(
                Doc::line().concat(exp(context, code)).concat(
                    if matches!(
                        inner,
                        Exp::LetBind(_, _) | Exp::Assign(_, _) | Exp::Declare(_)
                    ) {
                        Doc::text(";")
                    } else {
                        Doc::nil()
                    },
                ),
                4,
            ))
            .concat(Doc::line())
            .concat(Doc::text("}")),
        // Notice present: we always wrap in our own braces so the notice can sit at the
        // top of the body.
        (Exp::Seq(seq), Some(notice)) if seq.is_empty() => header
            .concat_space(Doc::text("{"))
            .concat(Doc::nest(Doc::line().concat(notice), 4))
            .concat(Doc::line())
            .concat(Doc::text("}")),
        (_, Some(notice)) => {
            let body = notice.concat(Doc::line()).concat(exp(context, code));
            header
                .concat_space(Doc::text("{"))
                .concat(Doc::nest(Doc::line().concat(body), 4))
                .concat(Doc::line())
                .concat(Doc::text("}"))
        }
    }
}

/// Look through any number of `Exp::Block` wrappers - used by the function-body dispatcher
/// to decide which braces strategy applies based on the underlying shape.
fn peek_block(exp: &Exp) -> &Exp {
    match exp {
        Exp::Block(_, body) => peek_block(body),
        _ => exp,
    }
}

// -------------------------------------------------------------------------------------------------
// Header / type renderers (AST-driven, alias-aware)
//
// Anything that prints a `Type` ultimately bottoms out at a `TypeRef`'s `Display` impl, which
// already knows about `Aliased` vs. `Qualified`. The renderers below just walk the AST shapes
// in the same shape as `move_model_2::pretty_printer::fun_header` etc. - the difference is the
// types they read have been through `collect_uses`.

fn fun_header_doc(context: &Context, fun: &Function) -> Doc {
    let Function {
        name,
        visibility,
        is_entry,
        is_native: _,
        type_parameters,
        parameters,
        returns,
        code: _,
        unstructured_blocks: _,
    } = fun;

    let mut prefix_parts: Vec<Doc> = Vec::new();
    if let Some(v) = visibility_doc(*visibility) {
        prefix_parts.push(v);
    }
    if *is_entry {
        prefix_parts.push(D::text("entry"));
    }
    let prefix = if prefix_parts.is_empty() {
        D::nil()
    } else {
        D::intersperse(prefix_parts, D::space()).concat(D::space())
    };

    let name_doc = D::text("fun").concat_space(identifier_doc(name.as_str()));

    let tparams_doc = if type_parameters.is_empty() {
        D::nil()
    } else {
        // Function type parameters are abilities-only in bytecode (no phantom marker on
        // function tparams). Render as `T{i}` with optional `: abilities` constraints.
        D::angles(
            D::intersperse(
                type_parameters
                    .iter()
                    .enumerate()
                    .map(|(i, abilities)| fun_tparam_doc(i, *abilities)),
                D::text(",").concat(D::space()),
            )
            .group(),
        )
    };

    let params_doc = {
        // Parameter names follow the same `l{i}` scheme as `term_reconstruction::local_name`.
        let parts = parameters.iter().enumerate().map(|(i, ty)| {
            context.binding(&format!("l{i}"))
                .concat(D::text(":"))
                .group()
                .concat_space(type_doc(ty))
                .group()
        });
        D::intersperse(parts, D::text(",").concat(D::space()))
            .group()
            .parens()
    };

    let ret_doc = returns_doc(returns);

    prefix
        .concat(name_doc)
        .concat(tparams_doc)
        .concat(params_doc)
        .concat(ret_doc)
        .group()
}

fn returns_doc(rets: &[Type]) -> Doc {
    match rets {
        [] => D::nil(),
        [t] => D::text(": ").concat(type_doc(t)),
        many => {
            let items = many.iter().map(type_doc);
            D::text(": ").concat(
                D::softline()
                    .concat(D::intersperse(items, D::text(",").concat(D::softline())))
                    .nest(4)
                    .parens()
                    .group(),
            )
        }
    }
}

fn visibility_doc(v: Visibility) -> Option<Doc> {
    match v {
        Visibility::Private => None,
        Visibility::Public => Some(D::text("public")),
        Visibility::Friend => Some(D::text("public(friend)")),
    }
}

fn fun_tparam_doc(idx: usize, constraints: AbilitySet) -> Doc {
    let name = D::text(format!("T{idx}"));
    if let Some(c) = ability_constraints_doc(constraints) {
        name.concat(D::text(":")).concat_space(c).group()
    } else {
        name
    }
}

fn datatype_tparam_doc(idx: usize, tp: &DatatypeTyParameter) -> Doc {
    let phantom = if tp.is_phantom {
        D::text("phantom").concat(D::space())
    } else {
        D::nil()
    };
    let name = phantom.concat(D::text(format!("T{idx}")));
    if let Some(c) = ability_constraints_doc(tp.constraints) {
        name.concat(D::text(":")).concat_space(c).group()
    } else {
        name
    }
}

/// Render the abilities in an `AbilitySet`, in the same order as
/// `move_model_2::summary::Ability` (copy, drop, key, store) so output stays stable against
/// any upstream changes to AbilitySet iteration. `sep` is the joiner - `+` for constraints
/// in type-parameter positions, `,` for struct/enum `has` clauses.
fn ability_parts(s: AbilitySet) -> Vec<Doc> {
    let mut parts: Vec<Doc> = Vec::new();
    if s.has_copy() {
        parts.push(D::text("copy"));
    }
    if s.has_drop() {
        parts.push(D::text("drop"));
    }
    if s.has_key() {
        parts.push(D::text("key"));
    }
    if s.has_store() {
        parts.push(D::text("store"));
    }
    parts
}

/// `copy + drop + key + store` rendering for type-parameter constraints. Returns `None` when
/// the set is empty so callers can elide the `: ` separator entirely.
fn ability_constraints_doc(s: AbilitySet) -> Option<Doc> {
    let parts = ability_parts(s);
    if parts.is_empty() {
        None
    } else {
        Some(D::intersperse(parts, D::text(" + ")).group())
    }
}

/// `has copy, drop` ability list for struct/enum declarations - same set as
/// `ability_constraints_doc` but comma-separated instead of `+`-separated.
fn ability_list_doc(s: AbilitySet) -> Option<Doc> {
    let parts = ability_parts(s);
    if parts.is_empty() {
        None
    } else {
        Some(D::intersperse(parts, D::text(",").concat(D::space())).group())
    }
}

fn struct_doc(s: &Struct, legacy: bool) -> Doc {
    let Struct {
        name,
        abilities,
        type_parameters,
        fields,
    } = s;

    let tparams = if type_parameters.is_empty() {
        D::nil()
    } else {
        D::angles(
            D::intersperse(
                type_parameters
                    .iter()
                    .enumerate()
                    .map(|(i, tp)| datatype_tparam_doc(i, tp)),
                D::text(",").concat(D::space()),
            )
            .group(),
        )
    };
    let abilities_doc = ability_list_doc(*abilities)
        .map(|c| D::softline().concat(D::text("has").concat_space(c)).group())
        .unwrap_or(D::nil());

    D::text(if legacy { "struct" } else { "public struct" })
        .concat_space(identifier_doc(name.as_str()))
        .concat(tparams)
        .group()
        .concat(abilities_doc)
        .concat_space(fields_doc(fields))
        .group()
}

fn enum_doc(e: &Enum) -> Doc {
    let Enum {
        name,
        abilities,
        type_parameters,
        variants,
    } = e;

    let tparams = if type_parameters.is_empty() {
        D::nil()
    } else {
        D::angles(
            D::intersperse(
                type_parameters
                    .iter()
                    .enumerate()
                    .map(|(i, tp)| datatype_tparam_doc(i, tp)),
                D::text(",").concat(D::space()),
            )
            .group(),
        )
    };
    let abilities_doc = ability_list_doc(*abilities)
        .map(|c| D::softline().concat(D::text("has").concat_space(c)).group())
        .unwrap_or(D::nil());

    let variants_doc = D::intersperse(
        variants.iter().map(|v| variant_doc(v).concat(D::text(","))),
        D::line(),
    );

    D::text("public enum")
        .concat_space(identifier_doc(name.as_str()))
        .concat(tparams)
        .group()
        .concat(abilities_doc)
        .concat_space(
            D::line()
                .concat(variants_doc.indent(4))
                .concat(D::line())
                .braces(),
        )
}

fn variant_doc(v: &Variant) -> Doc {
    let Variant { name, fields } = v;
    if fields.is_empty() {
        identifier_doc(name.as_str())
    } else {
        identifier_doc(name.as_str()).concat_space(fields_doc(fields))
    }
}

/// `{ name: ty, ... }` - used for both struct fields and enum variant fields. Empty fields
/// render as `{}`. Wide-vs.-tall layout mirrors model-2's `Fields::to_doc` so output stays
/// stable: the wide form is `{ a: A, b: B }`, the tall form has each field on its own line
/// with a trailing comma.
fn fields_doc(fields: &[(Symbol, Type)]) -> Doc {
    if fields.is_empty() {
        return D::nil().braces();
    }
    let items: Vec<Doc> = fields
        .iter()
        .map(|(name, ty)| {
            identifier_doc(name.as_str())
                .concat(D::text(":"))
                .concat_space(type_doc(ty))
        })
        .collect();

    let wide = D::space().concat(
        D::intersperse(items.iter().cloned(), D::text(",").concat(D::space())).concat(D::space()),
    );
    let tall = D::line()
        .concat(
            D::intersperse(items, D::text(",").concat(D::line()))
                .concat(D::text(","))
                .indent(4),
        )
        .concat(D::line())
        .group();
    D::alt(wide, tall).group().braces()
}

fn type_doc(t: &Type) -> Doc {
    match t {
        Type::Bool => D::text("bool"),
        Type::U8 => D::text("u8"),
        Type::U16 => D::text("u16"),
        Type::U32 => D::text("u32"),
        Type::U64 => D::text("u64"),
        Type::U128 => D::text("u128"),
        Type::U256 => D::text("u256"),
        Type::Address => D::text("address"),
        Type::Signer => D::text("signer"),
        Type::Vector(inner) => D::text("vector").concat(D::angles(type_doc(inner))).group(),
        Type::Reference(is_mut, inner) => {
            let head = if *is_mut {
                D::text("&mut").concat(D::space())
            } else {
                D::text("&")
            };
            head.concat(type_doc(inner)).group()
        }
        Type::TypeParameter(idx) => D::text(format!("T{idx}")),
        Type::Datatype(dt) => datatype_doc(dt),
    }
}

fn datatype_doc(dt: &Datatype) -> Doc {
    let Datatype {
        type_ref,
        type_arguments,
    } = dt;
    let head = D::text(format!("{type_ref}"));
    if type_arguments.is_empty() {
        head
    } else {
        head.concat(D::angles(
            D::intersperse(
                type_arguments.iter().map(type_doc),
                D::text(",").concat(D::space()),
            )
            .group(),
        ))
        .group()
    }
}

fn exp(context: &Context, exp: &Exp) -> Doc {
    fn braces_block(body: Doc) -> Doc {
        D::braces(D::line().concat(body.indent(4)).concat(D::line()))
    }

    // Render a list of statements separated by lines. `Block(N, body)` items get a leading
    // `/* block N */` comment; if `body` is a `Seq`, its items are inlined as siblings (no
    // nested braces), so the comment marks the start of the block and the statements continue
    // until the next block marker or the end of the enclosing sequence.
    fn stmts<'a, I>(context: &Context, it: I) -> Doc
    where
        I: IntoIterator<Item = &'a Exp>,
    {
        let mut docs: Vec<Doc> = Vec::new();
        for e in it {
            push_stmt(context, e, &mut docs);
        }
        D::intersperse(docs, D::text(";").concat(D::line()))
    }

    fn push_stmt(context: &Context, e: &Exp, out: &mut Vec<Doc>) {
        match e {
            Exp::Block(id, body) => {
                out.push(D::text(format!("/* block {id} */")));
                match &**body {
                    Exp::Seq(vs) => {
                        for v in vs {
                            push_stmt(context, v, out);
                        }
                    }
                    inner => push_stmt(context, inner, out),
                }
            }
            _ => out.push(recur(context, e)),
        }
    }

    // Expression-ish printers --------------------------------------------

    fn recur(context: &Context, e: &Exp) -> Doc {
        match e {
            Exp::Break(label) => match label {
                Some(l) => D::text(format!("break 'loop_{}", l)),
                None => D::text("break"),
            },
            Exp::Continue(label) => match label {
                Some(l) => D::text(format!("continue 'loop_{}", l)),
                None => D::text("continue"),
            },
            Exp::Return(es) => match &es[..] {
                [] => D::text("return"),
                [x] => D::text("return").concat_space(recur(context, x)),
                _ => D::text("return").concat_space(exp_list(context, es).parens()),
            },
            Exp::Assign(lhs, rhs) => match &lhs[..] {
                [] => recur(context, rhs),
                [x] => D::text(x)
                    .concat_space(D::text("="))
                    .concat_space(recur(context, rhs)),
                _ => {
                    let lhs =
                        D::intersperse(lhs.iter().map(D::text), D::text(",").concat(D::space()))
                            .parens()
                            .group();
                    lhs.concat_space(D::text("="))
                        .concat_space(recur(context, rhs))
                }
            },
            Exp::LetBind(lhs, rhs) => {
                let lhs_doc = match &lhs[..] {
                    [] => D::text("_"),
                    [x] => context.binding(x),
                    _ => D::parens(D::intersperse(
                        lhs.iter().map(|x| context.binding(x)),
                        D::text(",").concat(D::space()),
                    ))
                    .group(),
                };
                D::text("let")
                    .concat_space(lhs_doc)
                    .concat_space(D::text("="))
                    .concat_space(recur(context, rhs))
            }
            Exp::Declare(lhs) => {
                let lhs_doc = match &lhs[..] {
                    [] => D::text("_"),
                    [x] => context.binding(x),
                    _ => D::parens(D::intersperse(
                        lhs.iter().map(|x| context.binding(x)),
                        D::text(",").concat(D::space()),
                    ))
                    .group(),
                };
                D::text("let").concat_space(lhs_doc)
            }
            Exp::Call(target, args) => {
                let head = if target.module.is_builtin() {
                    identifier_doc(target.function.as_str())
                } else {
                    D::text(format!("{}::", target.module)).concat(identifier_doc(target.function.as_str()))
                };
                let head = if target.type_arguments.is_empty() {
                    head
                } else {
                    head.concat(D::angles(D::intersperse(
                        target.type_arguments.iter().map(type_doc),
                        D::text(",").concat(D::space()),
                    )))
                    .group()
                };
                head.concat(exp_list(context, args).parens())
            }
            Exp::Abort(e) => D::text("abort").concat_space(recur(context, e)),
            Exp::Borrow(mutable, e) => {
                let operand = match e.as_ref() {
                    Exp::Variable(_) | Exp::Value(_) | Exp::Constant(_) => recur(context, e),
                    _ => recur(context, e).parens(),
                };
                if *mutable {
                    D::text("&mut").concat_space(operand)
                } else {
                    D::text("&").concat(operand)
                }
            }
            Exp::Value(v) => value(v),
            Exp::Variable(s) => D::text(s),
            Exp::Constant(c) => context.get_constant(c),
            Exp::Seq(vs) => {
                let final_semi = matches!(
                    vs.last(),
                    Some(Exp::LetBind(_, _) | Exp::Assign(_, _) | Exp::Declare(_))
                );
                let mut stmts = stmts(context, vs);
                if final_semi {
                    stmts = stmts.concat(D::text(";"));
                }
                braces_block(stmts)
            }
            Exp::Loop(label, b) => {
                let header = match label {
                    Some(l) => D::text(format!("'loop_{}: loop", l)),
                    None => D::text("loop"),
                };
                header.concat_space(e_block(context, b))
            }
            Exp::While(label, c, b) => while_doc(context, *label, c, b),
            Exp::IfElse(c, t, e) => if_doc(context, c, t, e),
            Exp::Switch(subject, enum_ty, arms) => {
                let arms_doc = Doc::intersperse(
                    arms.iter().map(|(variant, body)| {
                        D::text(format!("{enum_ty}::{}", source_identifier(variant.as_str())))
                            .concat(if context.variant_fields.contains(&(enum_ty.to_string(), *variant)) {
                                D::text(" { .. }")
                            } else { D::nil() })
                            .concat_space(D::text("=>"))
                            .concat_space(e_block(context, body))
                    }),
                    D::text(",").concat(D::line()),
                );
                D::text("match")
                    .concat_space(D::parens(recur(context, subject)))
                    .concat_space(braces_block(arms_doc))
            }
            Exp::Match(subject, enum_ty, arms) => {
                let arms_doc = Doc::intersperse(
                    arms.iter().map(|(variant, fields, body)| {
                        let Some(variant) = variant else {
                            return D::text("_ =>").concat_space(e_block(context, body));
                        };
                        let mut pat = D::text(format!("{enum_ty}::{}", source_identifier(variant.as_str())));
                        if !fields.is_empty() {
                            let field_doc = Doc::intersperse(
                                fields.iter().map(|(sym, name)| {
                                    identifier_doc(sym.as_str()).concat(D::text(": ")).concat(context.binding(name))
                                }),
                                D::text(", "),
                            );
                            pat = pat
                                .concat_space(D::text("{"))
                                .concat_space(field_doc)
                                .concat_space(D::text("}"));
                        } else if context.variant_fields.contains(&(enum_ty.to_string(), *variant)) {
                            pat = pat.concat(D::text(" { .. }"));
                        }
                        pat.concat_space(D::text("=>"))
                            .concat_space(e_block(context, body))
                    }),
                    D::text(",").concat(D::line()),
                );
                D::text("match")
                    .concat_space(D::parens(recur(context, subject)))
                    .concat_space(braces_block(arms_doc))
            }
            Exp::MatchLit(scrutinee, arms) => {
                let arms_doc = Doc::intersperse(
                    arms.iter().map(|(lit, body)| {
                        D::text(lit.to_string())
                            .concat_space(D::text("=>"))
                            .concat_space(e_block(context, body))
                    }),
                    D::text(",").concat(D::line()),
                );
                D::text("match")
                    .concat_space(D::parens(recur(context, scrutinee)))
                    .concat_space(braces_block(arms_doc))
            }
            Exp::Primitive { op, args } => primitive_op_doc(context, op, args),
            Exp::Data { op, args } => data_op_doc(context, op, args),
            Exp::Unpack(struct_ty, items, exp) => {
                let items_doc = fields(context, items);
                D::text("let")
                    .concat_space(D::text(format!("{struct_ty}")))
                    .concat_space(items_doc)
                    .concat_space(D::text("="))
                    .concat_space(recur(context, exp))
            }
            Exp::VecUnpack(lhs, exp) => {
                if lhs.is_empty() {
                    D::text("std::vector::destroy_empty").concat(recur(context, exp).parens())
                } else {
                    D::text("/* UNSUPPORT OP: MULTIARG VEC UNPACK ON ")
                        .concat(recur(context, exp))
                        .concat(D::text(" */"))
                }
            }
            Exp::UnpackVariant(unpack_kind, (enum_ty, variant), items, exp) => {
                let items_doc = fields(context, items);
                let rhs_prefix = match unpack_kind {
                    ast::UnpackKind::Value => "",
                    ast::UnpackKind::ImmRef => "&",
                    ast::UnpackKind::MutRef => "&mut ",
                };
                let rhs = D::text(rhs_prefix).concat(recur(context, exp));
                D::text("let")
                    .concat_space(D::text(format!("{enum_ty}::{}", source_identifier(variant.as_str()))))
                    .concat_space(items_doc)
                    .concat_space(D::text("="))
                    .concat_space(rhs)
            }
            Exp::Unstructured(nodes) => {
                D::text("unstructured").concat_space(unstructured_block(context, nodes))
            }
            // Expression-position Block: emit an inline `/* block N */` comment and recur
            // into the body. Statement-position rendering goes through `stmts` / `push_stmt`,
            // which keeps the comment on its own line above the inlined body items.
            Exp::Block(id, body) => {
                D::text(format!("/* block {id} */")).concat_space(recur(context, body))
            }
        }
    }

    fn e_block(context: &Context, e: &Exp) -> Doc {
        // Peel `Block` wrappers, collecting `/* block N */` comments to lead the brace-block,
        // then delegate the inner shape (Seq -> stmts; single Exp -> statement).
        let mut headers: Vec<Doc> = Vec::new();
        let mut inner = e;
        while let Exp::Block(id, body) = inner {
            headers.push(D::text(format!("/* block {id} */")));
            inner = body;
        }
        match inner {
            Exp::Seq(vs) => {
                let final_semi = matches!(
                    vs.last(),
                    Some(Exp::LetBind(_, _) | Exp::Assign(_, _) | Exp::Declare(_))
                );
                let mut docs = headers;
                for v in vs {
                    push_stmt(context, v, &mut docs);
                }
                let mut body = D::intersperse(docs, D::text(";").concat(D::line()));
                if final_semi {
                    body = body.concat(D::text(";"));
                }
                braces_block(body)
            }
            other => {
                let final_semi = matches!(
                    other,
                    Exp::LetBind(_, _) | Exp::Assign(_, _) | Exp::Declare(_)
                );
                let mut docs = headers;
                docs.push(recur(context, other));
                let mut body = D::intersperse(docs, D::text(";").concat(D::line()));
                if final_semi {
                    body = body.concat(D::text(";"));
                }
                braces_block(body)
            }
        }
    }

    fn unstructured_block(context: &Context, nodes: &[ast::UnstructuredNode]) -> Doc {
        let nodes_doc = D::intersperse(
            nodes.iter().map(|node| unstructured_node(context, node)),
            D::line(),
        );
        braces_block(nodes_doc)
    }

    fn unstructured_node(context: &Context, node: &ast::UnstructuredNode) -> Doc {
        match node {
            ast::UnstructuredNode::Labeled(label, body) => {
                D::text(format!("'label_{}:", label)).concat_space(e_block(context, body))
            }
            ast::UnstructuredNode::Statement(exp) => recur(context, exp),
            ast::UnstructuredNode::Goto(label) => D::text(format!("goto 'label_{};", label)),
        }
    }

    fn while_doc(context: &Context, label: Option<ast::Label>, cond: &Exp, body: &Exp) -> Doc {
        let header = match label {
            Some(l) => D::text(format!("'loop_{}: while", l)),
            None => D::text("while"),
        };
        header
            .concat_space(recur(context, cond).parens())
            .concat_space(e_block(context, body))
    }

    fn if_doc(context: &Context, cond: &Exp, then_b: &Exp, else_b: &Option<Exp>) -> Doc {
        let then_block = e_block(context, then_b);
        match else_b {
            None => D::text("if")
                .concat_space(recur(context, cond).parens())
                .concat_space(then_block),
            Some(e) => {
                let else_block = e_block(context, e);
                D::text("if")
                    .concat_space(recur(context, cond).parens())
                    .concat_space(then_block)
                    .concat_space(D::text("else"))
                    .concat_space(else_block)
            }
        }
    }
    recur(context, exp)
}

/// Render a list of expressions separated by commas.
fn exp_list<'a, I>(context: &Context, it: I) -> Doc
where
    I: IntoIterator<Item = &'a Exp>,
{
    D::intersperse(
        it.into_iter().map(|e| exp(context, e)),
        D::text(",").concat(D::space()),
    )
}

/// Render a list of fields (name, type) separated by commas and enclosed in braces.
fn fields(context: &Context, fields: &[(Symbol, String)]) -> Doc {
    if fields.is_empty() {
        return D::nil().braces();
    };
    let doc = D::intersperse(
        fields.iter().map(|(name, ty)| {
            identifier_doc(name.as_str())
                .concat(D::text(":"))
                .concat_space(context.binding(ty))
        }),
        D::text(",").concat(D::softline()),
    );
    D::text("{")
        .concat(D::softline().concat(doc).nest(4))
        .concat(D::softline())
        .concat(D::text("}"))
        .group()
}

fn legacy_vector_call(context: &Context, name: &str, args: &[Exp]) -> Doc {
    // Sui's fake_natives::resolve_builtin checks the *named* std address.
    // A numeric 0x1 path emits Call instead of the original Vec* instruction,
    // even though its numeric module identity is the same. Preserve the opcode.
    D::text(format!("std::vector::{name}")).concat(exp_list(context, args).parens())
}

// Constructor type arguments live on the bytecode operation, outside the
// source-level alias pass. Keep nested datatype paths fully qualified here.
fn instantiated_name(name: Symbol, types: &Signature<Symbol>) -> Doc {
    let head = identifier_doc(name.as_str());
    if types.is_empty() {
        return head;
    }
    head.concat(D::angles(D::intersperse(
        types.iter().map(|ty| type_doc(&Type::from_normalized(ty))),
        D::text(", "),
    )))
}

fn data_op_doc(context: &Context, op: &DataOp, args: &[Exp]) -> Doc {
    fn maybe_parens(context: &Context, e: &Exp) -> Doc {
        match e {
            Exp::Variable(_) | Exp::Value(_) | Exp::Constant(_) => exp(context, e),
            _ => exp(context, e).parens(),
        }
    }

    /// Receiver for method syntax (`.foo(...)`). Move's `.method` auto-borrows, so a
    /// `Borrow(_, inner)` arg means we emit `inner.method(...)` rather than `&inner.method(...)`
    /// - the latter parses as `&(inner.method())` and would give us the wrong type.
    fn method_receiver(context: &Context, e: &Exp) -> Doc {
        match e {
            Exp::Borrow(_, inner) => maybe_parens(context, inner),
            _ => maybe_parens(context, e),
        }
    }

    match op {
        // Preserve mutable borrows when reading. Printing them as plain x.f or
        // v[i] makes Move 2024 emit FreezeRef + an immutable borrow instead.
        // The VM charges those instructions differently, despite the same value.
        DataOp::ReadRef => match &args[0] {
            Exp::Data {
                op: DataOp::ImmBorrowField(field_ref),
                args: inner,
            } if !context.legacy => maybe_parens(context, &inner[0])
                .concat(D::text("."))
                .concat(identifier_doc(field_ref.field.name.as_str())),
            Exp::Data {
                op: DataOp::VecImmBorrow(_),
                args: inner,
            } if !context.legacy => maybe_parens(context, &inner[0])
                .concat(D::text("["))
                .concat(exp(context, &inner[1]))
                .concat(D::text("]")),
            _ => D::text("*").concat(maybe_parens(context, &args[0])),
        },

        DataOp::WriteRef => D::text("*")
            .concat(maybe_parens(context, &args[0]))
            .concat_space(D::text("="))
            .concat_space(exp(context, &args[1])),
        DataOp::FreezeRef => D::text("freeze").concat(exp(context, &args[0]).parens()),

        DataOp::MutBorrowField(field_ref) => D::text("&mut ")
            .concat(maybe_parens(context, &args[0]))
            .concat(D::text("."))
            .concat(identifier_doc(field_ref.field.name.as_str())),

        DataOp::ImmBorrowField(field_ref) => D::text("&")
            .concat(maybe_parens(context, &args[0]))
            .concat(D::text("."))
            .concat(identifier_doc(field_ref.field.name.as_str())),

        DataOp::VecPack(element) => D::text("vector")
            .concat(D::angles(type_doc(&Type::from_normalized(element))))
            .concat(D::text("["))
            .concat(exp_list(context, args))
            .concat(D::text("]")),

        DataOp::VecLen(_) if context.legacy => legacy_vector_call(context, "length", args),
        DataOp::VecImmBorrow(_) if context.legacy => legacy_vector_call(context, "borrow", args),
        DataOp::VecMutBorrow(_) if context.legacy => legacy_vector_call(context, "borrow_mut", args),
        DataOp::VecPushBack(_) if context.legacy => legacy_vector_call(context, "push_back", args),
        DataOp::VecPopBack(_) if context.legacy => legacy_vector_call(context, "pop_back", args),
        DataOp::VecSwap(_) if context.legacy => legacy_vector_call(context, "swap", args),
        DataOp::VecLen(_) => method_receiver(context, &args[0]).concat(D::text(".length()")),

        DataOp::VecImmBorrow(_) => D::text("&")
            .concat(maybe_parens(context, &args[0]))
            .concat(D::text("["))
            .concat(exp(context, &args[1]))
            .concat(D::text("]")),

        DataOp::VecMutBorrow(_) => D::text("&mut ")
            .concat(maybe_parens(context, &args[0]))
            .concat(D::text("["))
            .concat(exp(context, &args[1]))
            .concat(D::text("]")),

        DataOp::VecPushBack(_) => method_receiver(context, &args[0])
            .concat(D::text(".push_back("))
            .concat(exp(context, &args[1]))
            .concat(D::text(")")),

        DataOp::VecPopBack(_) => method_receiver(context, &args[0]).concat(D::text(".pop_back()")),

        DataOp::VecSwap(_) => method_receiver(context, &args[0])
            .concat(D::text(".swap("))
            .concat(exp(context, &args[1]))
            .concat(D::text(", "))
            .concat(exp(context, &args[2]))
            .concat(D::text(")")),

        DataOp::PackVariant(variant) => {
            let fields = &variant.variant.fields.0;
            assert!(fields.len() == args.len());
            let enum_name = variant.enum_.name;
            let tag = D::text("::").concat(identifier_doc(variant.variant.name.as_str()));
            let ty = instantiated_name(enum_name, &variant.instantiation);
            // Move accepts E<T>::V { ... }, but a fieldless variant is a
            // bare path. Ascribe its result so a discarded phantom T survives.
            if fields.is_empty() {
                let bare = identifier_doc(enum_name.as_str()).concat(tag);
                return if variant.instantiation.is_empty() {
                    bare
                } else {
                    bare.concat(D::text(": ")).concat(ty).parens()
                };
            }
            ty.concat(tag).concat_space(
                D::space()
                    .concat(D::intersperse(
                        fields.iter().zip(args.iter()).map(|((name, _ty), e)| {
                            identifier_doc(name.as_str())
                                .concat(D::text(":"))
                                .concat_space(exp(context, e))
                        }),
                        D::text(",").concat(D::space()),
                    ))
                    .concat(D::space())
                    .braces()
            )
        }

        DataOp::Pack(struct_) => {
            let fields = &struct_.struct_.fields.0;
            assert!(fields.len() == args.len());
            let struct_name = struct_.struct_.name;
            instantiated_name(struct_name, &struct_.type_arguments).concat_space(if fields.is_empty() {
                D::nil().braces()
            } else {
                D::space()
                    .concat(D::intersperse(
                        fields.iter().zip(args.iter()).map(|((name, _ty), e)| {
                            identifier_doc(name.as_str())
                                .concat(D::text(":"))
                                .concat_space(exp(context, e))
                        }),
                        D::text(",").concat(D::space()),
                    ))
                    .concat(D::space())
                    .braces()
            })
        }

        DataOp::Unpack(_) => unreachable!("Unpack"),
        DataOp::VecUnpack(_) => unreachable!("VecUnpack"),

        DataOp::UnpackVariant(_)
        | DataOp::UnpackVariantImmRef(_)
        | DataOp::UnpackVariantMutRef(_) => unreachable!("Unpack variant"),
    }
}

fn primitive_op_doc(context: &Context, op: &PrimitiveOp, args: &[Exp]) -> Doc {
    fn precedence(op: &PrimitiveOp) -> u8 {
        match op {
            PrimitiveOp::Or => 1,
            PrimitiveOp::And => 2,
            PrimitiveOp::Equal
            | PrimitiveOp::NotEqual
            | PrimitiveOp::LessThan
            | PrimitiveOp::GreaterThan
            | PrimitiveOp::LessThanOrEqual
            | PrimitiveOp::GreaterThanOrEqual => 3,
            PrimitiveOp::CastU8
            | PrimitiveOp::CastU16
            | PrimitiveOp::CastU32
            | PrimitiveOp::CastU64
            | PrimitiveOp::CastU128
            | PrimitiveOp::CastU256 => 4,
            PrimitiveOp::BitOr => 5,
            PrimitiveOp::Xor => 6,
            PrimitiveOp::BitAnd => 7,
            PrimitiveOp::ShiftLeft | PrimitiveOp::ShiftRight => 8,
            PrimitiveOp::Add | PrimitiveOp::Subtract => 9,
            PrimitiveOp::Multiply | PrimitiveOp::Modulo | PrimitiveOp::Divide => 10,
            PrimitiveOp::Not => 11,
        }
    }

    fn is_cast(op: &PrimitiveOp) -> bool {
        matches!(
            op,
            PrimitiveOp::CastU8
                | PrimitiveOp::CastU16
                | PrimitiveOp::CastU32
                | PrimitiveOp::CastU64
                | PrimitiveOp::CastU128
                | PrimitiveOp::CastU256
        )
    }

    fn is_comparison(op: &PrimitiveOp) -> bool {
        matches!(
            op,
            PrimitiveOp::Equal
                | PrimitiveOp::NotEqual
                | PrimitiveOp::LessThan
                | PrimitiveOp::GreaterThan
                | PrimitiveOp::LessThanOrEqual
                | PrimitiveOp::GreaterThanOrEqual
        )
    }

    // Preserve the expression tree recovered from the bytecode stack. Parentheses are required
    // when a child binds less tightly, when a right child has the same precedence (the parser is
    // left-associative), and around casts nested inside another primitive expression. The last
    // rule also makes the cast boundary visually explicit in arithmetic such as
    // `(amount as u128) * ((100 - tolerance) as u128) / 100u128`.
    fn operand_doc(context: &Context, parent: &PrimitiveOp, child: &Exp, right_child: bool) -> Doc {
        let doc = exp(context, child);
        // Move's control expressions can absorb a following binary operator.
        // `a * if (c) { b } else { d } / e` parses as a * (if (...) / e).
        // Keep the recovered tree explicit even when the child is not a primitive.
        if matches!(
            child,
            Exp::IfElse(..) | Exp::Match(..) | Exp::MatchLit(..) | Exp::Switch(..) | Exp::Block(..)
        ) {
            return doc.parens();
        }
        let Exp::Primitive { op: child_op, .. } = child else {
            return doc;
        };

        let child_precedence = precedence(child_op);
        let parent_precedence = precedence(parent);
        let needs_parens = is_cast(child_op)
            || child_precedence < parent_precedence
            || (child_precedence == parent_precedence
                && (right_child || is_comparison(parent) || is_comparison(child_op)));

        if needs_parens {
            doc.parens()
        } else {
            doc
        }
    }

    let bin = |lhs: &Exp, sym: &str, rhs: &Exp| {
        operand_doc(context, op, lhs, false)
            .concat_space(D::text(sym.to_string()))
            .concat_space(operand_doc(context, op, rhs, true))
    };
    // Keep the established explicit grouping for short-circuit expressions. Besides being easy
    // to scan, this makes their control-flow boundaries visible in decompiled output.
    let bool_arg = |e: &Exp, right_child: bool| {
        if matches!(
            e,
            Exp::Primitive {
                op: PrimitiveOp::And | PrimitiveOp::Or,
                ..
            }
        ) {
            exp(context, e).parens()
        } else {
            operand_doc(context, op, e, right_child)
        }
    };
    let bool_bin = |lhs: &Exp, sym: &str, rhs: &Exp| {
        bool_arg(lhs, false)
            .concat_space(D::text(sym.to_string()))
            .concat_space(bool_arg(rhs, true))
    };
    let cast = |ty: &str| {
        let operand = match &args[0] {
            Exp::Variable(_) | Exp::Value(_) | Exp::Constant(_) => exp(context, &args[0]),
            _ => exp(context, &args[0]).parens(),
        };
        let doc = operand
            .concat_space(D::text("as"))
            .concat_space(D::text(ty.to_owned()));
        if context.legacy { doc.parens() } else { doc }
    };

    match op {
        PrimitiveOp::CastU8 => cast("u8"),
        PrimitiveOp::CastU16 => cast("u16"),
        PrimitiveOp::CastU32 => cast("u32"),
        PrimitiveOp::CastU64 => cast("u64"),
        PrimitiveOp::CastU128 => cast("u128"),
        PrimitiveOp::CastU256 => cast("u256"),

        PrimitiveOp::Add => bin(&args[0], "+", &args[1]),
        PrimitiveOp::Subtract => bin(&args[0], "-", &args[1]),
        PrimitiveOp::Multiply => bin(&args[0], "*", &args[1]),
        PrimitiveOp::Modulo => bin(&args[0], "%", &args[1]),
        PrimitiveOp::Divide => bin(&args[0], "/", &args[1]),
        PrimitiveOp::BitOr => bin(&args[0], "|", &args[1]),
        PrimitiveOp::BitAnd => bin(&args[0], "&", &args[1]),
        PrimitiveOp::Xor => bin(&args[0], "^", &args[1]),
        PrimitiveOp::Or => bool_bin(&args[0], "||", &args[1]),
        PrimitiveOp::And => bool_bin(&args[0], "&&", &args[1]),
        PrimitiveOp::Equal => bin(&args[0], "==", &args[1]),
        PrimitiveOp::NotEqual => bin(&args[0], "!=", &args[1]),
        PrimitiveOp::LessThan => bin(&args[0], "<", &args[1]),
        PrimitiveOp::GreaterThan => bin(&args[0], ">", &args[1]),
        PrimitiveOp::LessThanOrEqual => bin(&args[0], "<=", &args[1]),
        PrimitiveOp::GreaterThanOrEqual => bin(&args[0], ">=", &args[1]),

        PrimitiveOp::Not => D::text("!").concat(exp(context, &args[0]).parens()),

        PrimitiveOp::ShiftLeft => bin(&args[0], "<<", &args[1]),
        PrimitiveOp::ShiftRight => bin(&args[0], ">>", &args[1]),
    }
}

#[cfg(test)]
mod primitive_op_tests {
    use super::*;

    fn var(name: &str) -> Exp {
        Exp::Variable(name.to_owned())
    }

    fn primitive(op: PrimitiveOp, args: Vec<Exp>) -> Exp {
        Exp::Primitive { op, args }
    }

    fn render(e: &Exp) -> String {
        render_edition(e, false)
    }

    fn render_edition(e: &Exp, legacy: bool) -> String {
        let context = Context {
            legacy,
            constant_table: IndexMap::new(),
            mutable_locals: Default::default(),
            variant_fields: Default::default(),
        };
        exp(&context, e).render(100)
    }

    #[test]
    fn legacy_rendering_keeps_explicit_borrow_cast_and_mutability() {
        let e = Exp::Data { op: DataOp::VecMutBorrow(std::rc::Rc::new(move_binary_format::normalized::Type::U64)),
            args: vec![var("values"), var("index")] };
        assert_eq!(render_edition(&e,true), "std::vector::borrow_mut(values, index)");
        let read=Exp::Data { op:DataOp::ReadRef,args:vec![e] };
        assert_eq!(render_edition(&read,true), "*(std::vector::borrow_mut(values, index))");
        assert_eq!(render_edition(&primitive(PrimitiveOp::CastU64,vec![var("value")]),true),"(value as u64)");
        assert!(!legacy_expression(&Exp::Break(Some(1))));
        assert!(legacy_expression(&read));
    }

    #[test]
    fn mutable_vector_read_keeps_its_borrow_instruction() {
        let borrowed = Exp::Data {
            op: DataOp::VecMutBorrow(std::rc::Rc::new(move_binary_format::normalized::Type::U64)),
            args: vec![var("values"), var("index")],
        };
        assert_eq!(render(&Exp::Data { op: DataOp::ReadRef, args: vec![borrowed] }),
            "*(&mut values[index])");
    }

    #[test]
    fn arithmetic_keeps_bytecode_grouping_across_casts() {
        let percentage = primitive(
            PrimitiveOp::Subtract,
            vec![Exp::Value(Value::U64(100)), var("tolerance")],
        );
        let product = primitive(
            PrimitiveOp::Multiply,
            vec![
                primitive(PrimitiveOp::CastU128, vec![var("amount")]),
                primitive(PrimitiveOp::CastU128, vec![percentage]),
            ],
        );
        let expression = primitive(
            PrimitiveOp::Divide,
            vec![product, Exp::Value(Value::U128(100))],
        );

        assert_eq!(
            render(&expression),
            "(amount as u128) * ((100u64 - tolerance) as u128) / 100u128"
        );
    }

    #[test]
    fn right_nested_non_associative_arithmetic_is_parenthesized() {
        let expression = primitive(
            PrimitiveOp::Subtract,
            vec![
                var("a"),
                primitive(PrimitiveOp::Subtract, vec![var("b"), var("c")]),
            ],
        );

        assert_eq!(render(&expression), "a - (b - c)");
    }

    #[test]
    fn conditional_factor_cannot_capture_following_division() {
        let factor = Exp::IfElse(
            Box::new(var("c")),
            Box::new(var("b")),
            Box::new(Some(var("d"))),
        );
        let expression = primitive(
            PrimitiveOp::Divide,
            vec![
                primitive(PrimitiveOp::Multiply, vec![var("a"), factor]),
                var("e"),
            ],
        );
        let text = render(&expression);
        assert!(text.contains("a * (if"), "{text}");
        assert!(text.contains("}) / e"), "{text}");
    }

    #[test]
    fn short_circuit_preserves_the_control_expression_boundary() {
        for (op, token) in [(PrimitiveOp::And, "&&"), (PrimitiveOp::Or, "||")] {
            let cond = Exp::IfElse(
                Box::new(var("a")),
                Box::new(var("b")),
                Box::new(Some(var("c"))),
            );
            let e = primitive(op, vec![cond, var("d")]);
            let text = render(&e);
            assert!(text.starts_with("(if") && text.ends_with(&format!("}}) {token} d")), "{text}");
        }
    }

    #[test]
    fn borrow_preserves_arithmetic_operand_grouping() {
        for (op, token) in [(PrimitiveOp::Add, "+"), (PrimitiveOp::Subtract, "-")] {
            let value = primitive(op, vec![var("amount"), var("step")]);
            assert_eq!(
                render(&Exp::Borrow(false, Box::new(value.clone()))),
                format!("&(amount {token} step)")
            );
            assert_eq!(
                render(&Exp::Borrow(true, Box::new(value))),
                format!("&mut (amount {token} step)")
            );
        }
    }
}

fn value(v: &Value) -> Doc {
    match v {
        Value::Bool(b) => D::text(b.to_string()),
        Value::U8(u) => D::text(u.to_string()).concat(D::text("u8")),
        Value::U16(u) => D::text(u.to_string()).concat(D::text("u16")),
        Value::U32(u) => D::text(u.to_string()).concat(D::text("u32")),
        Value::U64(u) => D::text(u.to_string()).concat(D::text("u64")),
        Value::U128(u) => D::text(u.to_string()).concat(D::text("u128")),
        Value::U256(u) => D::text(u.to_string()).concat(D::text("u256")),
        Value::Address(a) => D::text(format!("@0x{:X}", a)),
        Value::Vector(values) => D::text("vector[")
            .concat(D::intersperse(
                values.iter().map(value),
                D::text(",").concat(D::space()),
            ))
            .concat(D::text("]")),
        Value::Struct(_) | Value::Signer(_) | Value::Variant(_) => unreachable!(),
    }
}
