//! Generates the Rust/Lua host bindings and LuaLS type definitions for a WIT world.
//!
//! WIT parsing is delegated to the `wit-parser` crate (already part of the
//! `wit-bindgen` dependency tree), so this module only deals with the resolved
//! interface model and code emission.

#![forbid(unsafe_code)]

use heck::{ToShoutySnakeCase, ToSnakeCase, ToUpperCamelCase};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use wit_parser::{
    Docs, Function, Interface, InterfaceId, PackageId, Resolve, Type, TypeDefKind, TypeId,
    TypeOwner, WorldId, WorldItem, WorldKey,
};

/// Lua registry key shared with the runtime setter for the user-provided
/// metatable applied to returned vector-like records.
const VECTOR_METATABLE_REGISTRY_KEY: &str = "luamagnetar.vector_metatable";

/// Runtime-only helpers exposed on the Lua `Bot` table.
const LUA_RUNTIME_API_DOCS: &str = r#"--- Sets the metatable applied to returned vector tables (`Vector`, `Position`, `Velocity`, and other x/y records).
--- Pass a Vector2 metatable to enable its methods and operators, or nil to clear it.
--- Call during startup before retrieving vectors from Bot.
--- To expose Vector2 methods to LuaLS, add `---@class Vector : Vector2` in your own code.
---@param metatable table|nil
function Bot.set_vector_metatable(metatable) end

"#;

const LUA_ENTRYPOINT_DOCS: &str = r#"--- Per-frame bot callback invoked once every simulation tick (100 Hz).
--- If a global `run()` function is also defined, `run()` takes priority and `tick()` will not be called.
function tick() end

--- `run()` is wrapped into a Lua coroutine that's resumed every tick.
--- This allows an infinite loop that calls either `coroutine.yield()` or `Bot.sleep()`
--- If `run()` returns, it restarts on the following tick, acting like `tick()`.
function run() end
"#;

/// Generated outputs for a WIT world.
#[derive(Debug)]
pub struct Generated {
    /// Rust bridge included by `luamagnetar-runtime`.
    pub rust_bridge: String,
    /// LuaLS type definitions embedded by the `luamagnetar` CLI.
    pub lua_types: String,
}

#[derive(Default)]
struct TempGen {
    next: usize,
}

impl TempGen {
    fn fresh(&mut self, prefix: &str) -> String {
        let id = self.next;
        self.next += 1;
        format!("{prefix}{id}")
    }
}

/// Parses `wit_path`, selects `world`, and generates the Rust bridge and Lua types.
pub fn generate(wit_path: &Path, world: &str) -> Result<Generated, String> {
    let mut resolve = Resolve::default();
    let (package, _sources) = resolve
        .push_path(wit_path)
        .map_err(|e| format!("failed to parse WIT `{}`: {e:#}", wit_path.display()))?;
    generate_from_resolve(&resolve, package, world)
}

fn generate_from_resolve(
    resolve: &Resolve,
    package: PackageId,
    world: &str,
) -> Result<Generated, String> {
    let world_id = resolve
        .select_world(&[package], Some(world))
        .map_err(|e| format!("failed to select WIT world `{world}`: {e:#}"))?;
    let generator = Generator { resolve };
    let interfaces = generator.world_interfaces(world_id)?;
    Ok(Generated {
        rust_bridge: generator.emit_rust_bridge(&interfaces)?,
        lua_types: generator.emit_lua_types(&interfaces)?,
    })
}

struct InterfaceInfo<'a> {
    rust_module: String,
    global_name: String,
    iface: &'a Interface,
}

struct Generator<'a> {
    resolve: &'a Resolve,
}

impl<'a> Generator<'a> {
    fn world_interfaces(&self, world_id: WorldId) -> Result<Vec<InterfaceInfo<'a>>, String> {
        let world = &self.resolve.worlds[world_id];
        let mut interfaces = Vec::new();
        for (key, item) in &world.imports {
            let WorldItem::Interface { id, .. } = item else {
                continue;
            };
            let iface = &self.resolve.interfaces[*id];
            let name = iface
                .name
                .as_deref()
                .or_else(|| match key {
                    WorldKey::Name(name) => Some(name.as_str()),
                    WorldKey::Interface(_) => None,
                })
                .ok_or_else(|| {
                    "anonymous interfaces in world imports are not supported".to_string()
                })?;
            let global_name = if name == "io" {
                "Bot".to_string()
            } else {
                name.to_snake_case()
            };
            interfaces.push(InterfaceInfo {
                rust_module: self.interface_rust_module(*id)?,
                global_name,
                iface,
            });
        }
        Ok(interfaces)
    }

    fn interface_rust_module(&self, id: InterfaceId) -> Result<String, String> {
        let iface = &self.resolve.interfaces[id];
        let iface_name = iface
            .name
            .as_deref()
            .ok_or_else(|| "anonymous interface in WIT package".to_string())?;
        let package_id = iface
            .package
            .ok_or_else(|| format!("interface `{iface_name}` has no package"))?;
        let package = &self.resolve.packages[package_id];
        Ok(format!(
            "crate::{}::{}::{}",
            package.name.namespace.to_snake_case(),
            package.name.name.to_snake_case(),
            iface_name.to_snake_case(),
        ))
    }

    fn type_rust_path(&self, fallback_module: &str, id: TypeId) -> Result<String, String> {
        let typedef = &self.resolve.types[id];
        let name = typedef
            .name
            .as_deref()
            .ok_or_else(|| "anonymous type used in WIT interface".to_string())?
            .to_upper_camel_case();
        let module = match typedef.owner {
            TypeOwner::Interface(owner) => self.interface_rust_module(owner)?,
            _ => fallback_module.to_string(),
        };
        Ok(format!("{module}::{name}"))
    }

    fn emit_rust_bridge(&self, interfaces: &[InterfaceInfo<'_>]) -> Result<String, String> {
        let mut out = String::from("// Auto-generated by luamagnetar-wit-lua. Do not edit.\n\n");
        for info in interfaces {
            self.emit_rust_interface(&mut out, info)?;
        }
        Ok(out)
    }

    fn type_is_string(&self, ty: Type) -> bool {
        match ty {
            Type::String => true,
            Type::Id(id) => {
                let mut current = id;
                for _ in 0..64 {
                    match &self.resolve.types[current].kind {
                        TypeDefKind::Type(Type::String) => return true,
                        TypeDefKind::Type(Type::Id(next)) => current = *next,
                        _ => return false,
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn type_is_number(&self, ty: Type) -> bool {
        match ty {
            Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::S8
            | Type::S16
            | Type::S32
            | Type::S64
            | Type::F32
            | Type::F64 => true,
            Type::Id(id) => match &self.resolve.types[id].kind {
                TypeDefKind::Type(inner) => self.type_is_number(*inner),
                _ => false,
            },
            _ => false,
        }
    }

    /// A vector-like record has exactly two numeric fields named `x` and `y`.
    fn record_is_vector_like(&self, id: TypeId) -> bool {
        let TypeDefKind::Record(record) = &self.resolve.types[id].kind else {
            return false;
        };
        if record.fields.len() != 2 {
            return false;
        }
        let mut has_x = false;
        let mut has_y = false;
        for field in &record.fields {
            match field.name.as_str() {
                "x" => {
                    if !self.type_is_number(field.ty) {
                        return false;
                    }
                    has_x = true;
                }
                "y" => {
                    if !self.type_is_number(field.ty) {
                        return false;
                    }
                    has_y = true;
                }
                _ => return false,
            }
        }
        has_x && has_y
    }

    fn interface_has_vector_record(&self, info: &InterfaceInfo<'_>) -> bool {
        info.iface.types.iter().any(|(name, id)| {
            name.as_str() == "vector"
                && matches!(self.resolve.types[*id].kind, TypeDefKind::Record(_))
                && self.record_is_vector_like(*id)
        })
    }

    fn effective_list_element(&self, ty: Type) -> Option<Type> {
        let Type::Id(id) = ty else {
            return None;
        };
        let mut current = id;
        for _ in 0..64 {
            match &self.resolve.types[current].kind {
                TypeDefKind::Type(Type::Id(next)) => current = *next,
                TypeDefKind::List(element) => return Some(*element),
                TypeDefKind::Type(Type::String) => return None,
                _ => return None,
            }
        }
        None
    }

    fn type_has_list(&self, ty: Type) -> bool {
        match ty {
            Type::Bool
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::S8
            | Type::S16
            | Type::S32
            | Type::S64
            | Type::F32
            | Type::F64
            | Type::Char
            | Type::ErrorContext => false,
            Type::String => true,
            Type::Id(id) => match &self.resolve.types[id].kind {
                TypeDefKind::Type(inner) => self.type_has_list(*inner),
                TypeDefKind::Record(record) => record
                    .fields
                    .iter()
                    .any(|field| self.type_has_list(field.ty)),
                TypeDefKind::Variant(variant) => variant
                    .cases
                    .iter()
                    .any(|case| case.ty.is_some_and(|ty| self.type_has_list(ty))),
                TypeDefKind::Option(payload) => self.type_has_list(*payload),
                TypeDefKind::Result(result) => {
                    result.ok.is_some_and(|ty| self.type_has_list(ty))
                        || result.err.is_some_and(|ty| self.type_has_list(ty))
                }
                TypeDefKind::Tuple(tuple) => tuple.types.iter().any(|ty| self.type_has_list(*ty)),
                TypeDefKind::List(_)
                | TypeDefKind::Map(_, _)
                | TypeDefKind::FixedLengthList(..) => true,
                TypeDefKind::Flags(_)
                | TypeDefKind::Enum(_)
                | TypeDefKind::Resource
                | TypeDefKind::Handle(_)
                | TypeDefKind::Future(_)
                | TypeDefKind::Stream(_)
                | TypeDefKind::Unknown => false,
            },
        }
    }

    fn rust_owned_type(&self, fallback_module: &str, ty: Type) -> Result<String, String> {
        Ok(match ty {
            Type::Bool => "bool".to_string(),
            Type::U8 => "u8".to_string(),
            Type::U16 => "u16".to_string(),
            Type::U32 => "u32".to_string(),
            Type::U64 => "u64".to_string(),
            Type::S8 => "i8".to_string(),
            Type::S16 => "i16".to_string(),
            Type::S32 => "i32".to_string(),
            Type::S64 => "i64".to_string(),
            Type::F32 => "f32".to_string(),
            Type::F64 => "f64".to_string(),
            Type::Char => "char".to_string(),
            Type::String => "String".to_string(),
            Type::ErrorContext => {
                return Err("unsupported WIT type `error-context` in Lua bindings".into());
            }
            Type::Id(id) => match &self.resolve.types[id].kind {
                TypeDefKind::Type(inner) => self.rust_owned_type(fallback_module, *inner)?,
                TypeDefKind::Record(_)
                | TypeDefKind::Enum(_)
                | TypeDefKind::Variant(_)
                | TypeDefKind::Flags(_) => self.type_rust_path(fallback_module, id)?,
                TypeDefKind::Option(payload) => {
                    format!(
                        "Option<{}>",
                        self.rust_owned_type(fallback_module, *payload)?
                    )
                }
                TypeDefKind::Result(result) => {
                    let ok = match result.ok {
                        Some(ty) => self.rust_owned_type(fallback_module, ty)?,
                        None => "()".to_string(),
                    };
                    let err = match result.err {
                        Some(ty) => self.rust_owned_type(fallback_module, ty)?,
                        None => "()".to_string(),
                    };
                    format!("Result<{ok}, {err}>")
                }
                TypeDefKind::List(element) => {
                    format!("Vec<{}>", self.rust_owned_type(fallback_module, *element)?)
                }
                TypeDefKind::Tuple(tuple) => {
                    if tuple.types.is_empty() {
                        "()".to_string()
                    } else {
                        let mut parts = Vec::with_capacity(tuple.types.len());
                        for element in &tuple.types {
                            parts.push(self.rust_owned_type(fallback_module, *element)?);
                        }
                        format!("({},)", parts.join(", "))
                    }
                }
                other => return Err(unsupported_type_message(other)),
            },
        })
    }

    fn flags_repr(
        &self,
        id: TypeId,
        flags: &wit_parser::Flags,
    ) -> Result<(&'static str, u64), String> {
        let name = self.resolve.types[id]
            .name
            .as_deref()
            .unwrap_or("<anonymous>");
        let count = flags.flags.len();
        if count == 0 {
            return Err(format!(
                "flags type `{name}` has no flags and is unsupported in Lua bindings"
            ));
        }
        if count > 64 {
            return Err(format!(
                "flags type `{name}` has {count} flags; Lua integer bitmasks support at most 64 flags"
            ));
        }
        let repr = match count {
            0..=8 => "u8",
            9..=16 => "u16",
            17..=32 => "u32",
            _ => "u64",
        };
        let mask = if count == 64 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        Ok((repr, mask))
    }

    fn emit_rust_interface(
        &self,
        out: &mut String,
        info: &InterfaceInfo<'_>,
    ) -> Result<(), String> {
        for function in info.iface.functions.values() {
            self.emit_rust_function(out, info, function)?;
            if self.is_record_return(function) {
                self.emit_rust_function_flat(out, info, function)?;
            }
        }

        let enums: Vec<(&str, &wit_parser::Enum)> = info
            .iface
            .types
            .iter()
            .filter_map(|(name, id)| match &self.resolve.types[*id].kind {
                TypeDefKind::Enum(enum_) => Some((name.as_str(), enum_)),
                _ => None,
            })
            .collect();
        let flat_count = info
            .iface
            .functions
            .values()
            .filter(|function| self.is_record_return(function))
            .count();

        writeln!(
            out,
            "pub unsafe fn register_{}(L: *mut lua_State) {{",
            info.global_name
        )
        .unwrap();
        writeln!(out, "    unsafe {{").unwrap();
        writeln!(
            out,
            "        lua_createtable(L, 0, {});",
            info.iface.functions.len() + flat_count + enums.len()
        )
        .unwrap();
        for function in info.iface.functions.values() {
            let name = function.name.to_snake_case();
            let field_keys = self.function_field_keys(function)?;
            for key in &field_keys {
                writeln!(out, "        lua_pushstring(L, c\"{key}\".as_ptr());").unwrap();
            }
            writeln!(
                out,
                "        lua_pushcclosure(L, l_{}_{name}, {});",
                info.global_name,
                field_keys.len()
            )
            .unwrap();
            writeln!(out, "        lua_setfield(L, -2, c\"{name}\".as_ptr());").unwrap();
            if self.is_record_return(function) {
                writeln!(
                    out,
                    "        lua_pushcclosure(L, l_{}_{name}_flat, 0);",
                    info.global_name
                )
                .unwrap();
                writeln!(
                    out,
                    "        lua_setfield(L, -2, c\"{name}_flat\".as_ptr());"
                )
                .unwrap();
            }
        }
        for (name, enum_) in enums {
            let type_name = name.to_upper_camel_case();
            writeln!(out, "        lua_createtable(L, 0, {});", enum_.cases.len()).unwrap();
            for (index, case) in enum_.cases.iter().enumerate() {
                let variant = case.name.to_shouty_snake_case();
                writeln!(out, "        lua_pushinteger(L, {index});").unwrap();
                writeln!(out, "        lua_setfield(L, -2, c\"{variant}\".as_ptr());").unwrap();
            }
            writeln!(
                out,
                "        lua_setfield(L, -2, c\"{type_name}\".as_ptr());"
            )
            .unwrap();
        }
        writeln!(
            out,
            "        lua_setglobal(L, c\"{}\".as_ptr());",
            info.global_name
        )
        .unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}\n").unwrap();
        Ok(())
    }

    fn emit_rust_function(
        &self,
        out: &mut String,
        info: &InterfaceInfo<'_>,
        function: &Function,
    ) -> Result<(), String> {
        let name = function.name.to_snake_case();
        writeln!(
            out,
            "unsafe extern \"C-unwind\" fn l_{}_{name}(L: *mut lua_State) -> c_int {{",
            info.global_name
        )
        .unwrap();
        writeln!(out, "    unsafe {{").unwrap();

        let mut tg = TempGen::default();
        let mut args = Vec::new();
        for (index, param) in function.params.iter().enumerate() {
            let arg = format!("a{}", index + 1);
            let call_arg =
                self.emit_param_conversion(out, &mut tg, &arg, index + 1, param.ty, info)?;
            args.push(call_arg);
        }

        let call = format!("{}::{name}({})", info.rust_module, args.join(", "));
        match function.result {
            Some(result) => {
                writeln!(out, "        let r = {call};").unwrap();
                let field_keys = self.function_field_keys(function)?;
                let key_indices: HashMap<String, usize> = field_keys
                    .into_iter()
                    .enumerate()
                    .map(|(index, key)| (key, index + 1))
                    .collect();
                self.emit_push_value(out, "r", result, 8, info, &key_indices, &mut tg)?;
                writeln!(out, "        1").unwrap();
            }
            None => {
                writeln!(out, "        {call};").unwrap();
                writeln!(out, "        0").unwrap();
            }
        }

        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}\n").unwrap();
        Ok(())
    }

    fn resolve_record(&self, ty: Type) -> Option<&wit_parser::Record> {
        match ty {
            Type::Id(id) => match &self.resolve.types[id].kind {
                TypeDefKind::Type(inner) => self.resolve_record(*inner),
                TypeDefKind::Record(record) => Some(record),
                _ => None,
            },
            _ => None,
        }
    }

    fn is_record_return(&self, function: &Function) -> bool {
        function
            .result
            .and_then(|result| self.resolve_record(result))
            .is_some()
    }

    fn collect_record_field_keys(&self, ty: Type, keys: &mut Vec<String>) {
        match ty {
            Type::Id(id) => match &self.resolve.types[id].kind {
                TypeDefKind::Type(inner) => self.collect_record_field_keys(*inner, keys),
                TypeDefKind::Record(record) => {
                    for field in &record.fields {
                        let field_name = field.name.to_snake_case();
                        if !keys.contains(&field_name) {
                            keys.push(field_name);
                        }
                        self.collect_record_field_keys(field.ty, keys);
                    }
                }
                TypeDefKind::Variant(variant) => {
                    for case in &variant.cases {
                        if let Some(ty) = case.ty {
                            self.collect_record_field_keys(ty, keys);
                        }
                    }
                }
                TypeDefKind::Option(payload) => self.collect_record_field_keys(*payload, keys),
                TypeDefKind::Result(result) => {
                    if let Some(ty) = result.ok {
                        self.collect_record_field_keys(ty, keys);
                    }
                    if let Some(ty) = result.err {
                        self.collect_record_field_keys(ty, keys);
                    }
                }
                TypeDefKind::List(element) => self.collect_record_field_keys(*element, keys),
                TypeDefKind::Tuple(tuple) => {
                    for ty in &tuple.types {
                        self.collect_record_field_keys(*ty, keys);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn function_field_keys(&self, function: &Function) -> Result<Vec<String>, String> {
        let mut keys = Vec::new();
        if let Some(result) = function.result {
            self.collect_record_field_keys(result, &mut keys);
        }
        Ok(keys)
    }

    fn emit_rust_function_flat(
        &self,
        out: &mut String,
        info: &InterfaceInfo<'_>,
        function: &Function,
    ) -> Result<(), String> {
        let name = function.name.to_snake_case();
        writeln!(
            out,
            "unsafe extern \"C-unwind\" fn l_{}_{name}_flat(L: *mut lua_State) -> c_int {{",
            info.global_name
        )
        .unwrap();
        writeln!(out, "    unsafe {{").unwrap();

        let mut tg = TempGen::default();
        let mut args = Vec::new();
        for (index, param) in function.params.iter().enumerate() {
            let arg = format!("a{}", index + 1);
            let call_arg =
                self.emit_param_conversion(out, &mut tg, &arg, index + 1, param.ty, info)?;
            args.push(call_arg);
        }

        let call = format!("{}::{name}({})", info.rust_module, args.join(", "));
        let result = function
            .result
            .ok_or_else(|| format!("flat binding requires a return type for `{name}`"))?;
        writeln!(out, "        let r = {call};").unwrap();
        let field_keys = HashMap::new();
        let count = self.emit_push_flat_value(out, "r", result, 8, info, &field_keys, &mut tg)?;
        writeln!(out, "        {count}").unwrap();

        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}\n").unwrap();
        Ok(())
    }

    fn emit_push_flat_value(
        &self,
        out: &mut String,
        expr: &str,
        ty: Type,
        indent: usize,
        info: &InterfaceInfo<'_>,
        field_keys: &HashMap<String, usize>,
        tg: &mut TempGen,
    ) -> Result<usize, String> {
        match ty {
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => {
                        self.emit_push_flat_value(out, expr, *inner, indent, info, field_keys, tg)
                    }
                    TypeDefKind::Record(record) => {
                        let mut count = 0;
                        for field in &record.fields {
                            let field_expr = format!("{expr}.{}", field.name.to_snake_case());
                            count += self.emit_push_flat_value(
                                out,
                                &field_expr,
                                field.ty,
                                indent,
                                info,
                                field_keys,
                                tg,
                            )?;
                        }
                        Ok(count)
                    }
                    _ => {
                        self.emit_push_value(out, expr, ty, indent, info, field_keys, tg)?;
                        Ok(1)
                    }
                }
            }
            _ => {
                self.emit_push_value(out, expr, ty, indent, info, field_keys, tg)?;
                Ok(1)
            }
        }
    }

    fn emit_param_conversion(
        &self,
        out: &mut String,
        tg: &mut TempGen,
        arg: &str,
        lua_index: usize,
        ty: Type,
        info: &InterfaceInfo<'_>,
    ) -> Result<String, String> {
        let pad = "        ";
        if self.type_is_string(ty) {
            self.emit_lua_string_borrowed(out, arg, lua_index, pad);
            return Ok(arg.to_string());
        }
        let lua_idx = lua_index.to_string();
        self.emit_lua_to_rust_owned(out, tg, &lua_idx, arg, ty, info, 8)?;
        if !self.type_has_list(ty) {
            return Ok(arg.to_string());
        }
        if self.effective_list_element(ty).is_some() {
            return Ok(format!("{arg}.as_slice()"));
        }
        if let Type::Id(id) = ty {
            if self.resolve.types[id].name.is_some() {
                return Ok(format!("&{arg}"));
            }
            let call_arg = format!("{arg}_arg");
            let adapter = self.borrow_adapter_expr(&format!("&{arg}"), ty, info, tg)?;
            writeln!(out, "{pad}let {call_arg} = {adapter};").unwrap();
            return Ok(call_arg);
        }
        Ok(arg.to_string())
    }

    fn emit_lua_string_borrowed(&self, out: &mut String, arg: &str, lua_index: usize, pad: &str) {
        writeln!(out, "{pad}let mut {arg}_len = 0usize;").unwrap();
        writeln!(
            out,
            "{pad}let {arg}_ptr = luaL_checklstring(L, {lua_index}, &mut {arg}_len);"
        )
        .unwrap();
        writeln!(
            out,
            "{pad}let {arg}_bytes = core::slice::from_raw_parts({arg}_ptr as *const u8, {arg}_len);"
        )
        .unwrap();
        writeln!(
            out,
            "{pad}let Ok({arg}) = core::str::from_utf8({arg}_bytes) else {{"
        )
        .unwrap();
        writeln!(
            out,
            "{pad}    return luaL_error(L, c\"invalid UTF-8 string\".as_ptr());"
        )
        .unwrap();
        writeln!(out, "{pad}}};").unwrap();
    }

    fn emit_lua_to_rust_owned(
        &self,
        out: &mut String,
        tg: &mut TempGen,
        lua_idx: &str,
        target: &str,
        ty: Type,
        info: &InterfaceInfo<'_>,
        indent: usize,
    ) -> Result<(), String> {
        let pad = " ".repeat(indent);
        match ty {
            Type::Bool => {
                writeln!(out, "{pad}let {target} = lua_toboolean(L, {lua_idx}) != 0;").unwrap();
            }
            Type::F32 | Type::F64 => {
                let rust_ty = rust_primitive(ty).unwrap();
                writeln!(
                    out,
                    "{pad}let {target} = luaL_checknumber(L, {lua_idx}) as {rust_ty};"
                )
                .unwrap();
            }
            Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::S8
            | Type::S16
            | Type::S32
            | Type::S64 => {
                let rust_ty = rust_primitive(ty).unwrap();
                writeln!(
                    out,
                    "{pad}let {target} = luaL_checkinteger(L, {lua_idx}) as {rust_ty};"
                )
                .unwrap();
            }
            Type::Char => {
                let raw = tg.fresh("ch");
                writeln!(out, "{pad}let {raw} = luaL_checkinteger(L, {lua_idx});").unwrap();
                writeln!(
                    out,
                    "{pad}let {target} = match u32::try_from({raw}).ok().and_then(char::from_u32) {{"
                )
                .unwrap();
                writeln!(out, "{pad}    Some(c) => c,").unwrap();
                writeln!(
                    out,
                    "{pad}    None => return luaL_error(L, c\"invalid char codepoint\".as_ptr()),"
                )
                .unwrap();
                writeln!(out, "{pad}}};").unwrap();
            }
            Type::String => {
                writeln!(out, "{pad}let mut {target}_len = 0usize;").unwrap();
                writeln!(
                    out,
                    "{pad}let {target}_ptr = luaL_checklstring(L, {lua_idx}, &mut {target}_len);"
                )
                .unwrap();
                writeln!(
                    out,
                    "{pad}let {target}_bytes = core::slice::from_raw_parts({target}_ptr as *const u8, {target}_len);"
                )
                .unwrap();
                writeln!(
                    out,
                    "{pad}let Ok({target}_str) = core::str::from_utf8({target}_bytes) else {{"
                )
                .unwrap();
                writeln!(
                    out,
                    "{pad}    return luaL_error(L, c\"invalid UTF-8 string\".as_ptr());"
                )
                .unwrap();
                writeln!(out, "{pad}}};").unwrap();
                writeln!(out, "{pad}let {target} = String::from({target}_str);").unwrap();
            }
            Type::ErrorContext => {
                return Err("unsupported WIT type `error-context` in Lua bindings".into());
            }
            Type::Id(id) => match &self.resolve.types[id].kind {
                TypeDefKind::Type(inner) => {
                    self.emit_lua_to_rust_owned(out, tg, lua_idx, target, *inner, info, indent)?;
                }
                TypeDefKind::Enum(enum_) => {
                    let path = self.type_rust_path(&info.rust_module, id)?;
                    let type_name = self.resolve.types[id]
                        .name
                        .as_deref()
                        .map(|name| name.to_upper_camel_case())
                        .unwrap_or_else(|| "enum".to_string());
                    writeln!(
                        out,
                        "{pad}let {target}: {path} = match luaL_checkinteger(L, {lua_idx}) {{"
                    )
                    .unwrap();
                    for (index, case) in enum_.cases.iter().enumerate() {
                        let variant = case.name.to_upper_camel_case();
                        writeln!(out, "{pad}    {index} => {path}::{variant},").unwrap();
                    }
                    writeln!(
                        out,
                        "{pad}    _ => return luaL_error(L, c\"invalid value for {type_name}\".as_ptr()),"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}};").unwrap();
                }
                TypeDefKind::Flags(flags) => {
                    let (repr, mask) = self.flags_repr(id, flags)?;
                    let path = self.type_rust_path(&info.rust_module, id)?;
                    let mask_lit = if mask == u64::MAX {
                        "u64::MAX".to_string()
                    } else {
                        format!("{mask}u64")
                    };
                    writeln!(
                        out,
                        "{pad}let {target} = {path}::from_bits_retain(((luaL_checkinteger(L, {lua_idx}) as u64) & {mask_lit}) as {repr});"
                    )
                    .unwrap();
                }
                TypeDefKind::Record(record) => {
                    let name = self.resolve.types[id].name.as_deref().unwrap_or("record");
                    let path = self.type_rust_path(&info.rust_module, id)?;
                    let table = tg.fresh("tbl");
                    writeln!(out, "{pad}if lua_istable(L, {lua_idx}) == 0 {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"expected table for record `{name}`\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                    writeln!(out, "{pad}let {table} = lua_absindex(L, {lua_idx});").unwrap();
                    let mut field_vars = Vec::new();
                    for field in &record.fields {
                        let field_key = field.name.to_snake_case();
                        let field_var = tg.fresh("f");
                        writeln!(
                            out,
                            "{pad}lua_getfield(L, {table}, c\"{field_key}\".as_ptr());"
                        )
                        .unwrap();
                        self.emit_lua_to_rust_owned(
                            out,
                            tg,
                            "-1",
                            &field_var,
                            field.ty,
                            info,
                            indent + 4,
                        )?;
                        writeln!(out, "{pad}lua_pop(L, 1);").unwrap();
                        field_vars.push((field_key, field_var));
                    }
                    if field_vars.is_empty() {
                        writeln!(out, "{pad}let {target} = {path} {{}};").unwrap();
                    } else {
                        writeln!(out, "{pad}let {target} = {path} {{").unwrap();
                        for (field_key, field_var) in field_vars {
                            writeln!(out, "{pad}    {field_key}: {field_var},").unwrap();
                        }
                        writeln!(out, "{pad}}};").unwrap();
                    }
                }
                TypeDefKind::List(element) => {
                    let table = tg.fresh("tbl");
                    let len = tg.fresh("len");
                    let vec = tg.fresh("vec");
                    let idx = tg.fresh("i");
                    let item = tg.fresh("item");
                    writeln!(out, "{pad}if lua_istable(L, {lua_idx}) == 0 {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"expected table for list\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                    writeln!(out, "{pad}let {table} = lua_absindex(L, {lua_idx});").unwrap();
                    writeln!(out, "{pad}let {len} = lua_rawlen(L, {table}) as usize;").unwrap();
                    writeln!(out, "{pad}let mut {vec} = Vec::with_capacity({len});").unwrap();
                    writeln!(out, "{pad}for {idx} in 1..={len} {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    lua_rawgeti(L, {table}, {idx} as lua_Integer);"
                    )
                    .unwrap();
                    self.emit_lua_to_rust_owned(out, tg, "-1", &item, *element, info, indent + 4)?;
                    writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                    writeln!(out, "{pad}    {vec}.push({item});").unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                    writeln!(out, "{pad}let {target} = {vec};").unwrap();
                }
                TypeDefKind::Option(payload) => {
                    let inner = tg.fresh("opt");
                    writeln!(
                        out,
                        "{pad}let {target} = if lua_isnoneornil(L, {lua_idx}) != 0 {{"
                    )
                    .unwrap();
                    writeln!(out, "{pad}    None").unwrap();
                    writeln!(out, "{pad}}} else {{").unwrap();
                    self.emit_lua_to_rust_owned(
                        out,
                        tg,
                        lua_idx,
                        &inner,
                        *payload,
                        info,
                        indent + 4,
                    )?;
                    writeln!(out, "{pad}    Some({inner})").unwrap();
                    writeln!(out, "{pad}}};").unwrap();
                }
                TypeDefKind::Tuple(tuple) => {
                    let table = tg.fresh("tbl");
                    let len = tg.fresh("len");
                    let arity = tuple.types.len();
                    writeln!(out, "{pad}if lua_istable(L, {lua_idx}) == 0 {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"expected table for tuple\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                    writeln!(out, "{pad}let {table} = lua_absindex(L, {lua_idx});").unwrap();
                    writeln!(out, "{pad}let {len} = lua_rawlen(L, {table}) as usize;").unwrap();
                    writeln!(out, "{pad}if {len} != {arity} {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"expected tuple of length {arity}\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                    let mut items = Vec::with_capacity(arity);
                    for (index, element) in tuple.types.iter().enumerate() {
                        let item = tg.fresh("item");
                        writeln!(
                            out,
                            "{pad}lua_rawgeti(L, {table}, {} as lua_Integer);",
                            index + 1
                        )
                        .unwrap();
                        self.emit_lua_to_rust_owned(
                            out,
                            tg,
                            "-1",
                            &item,
                            *element,
                            info,
                            indent + 4,
                        )?;
                        writeln!(out, "{pad}lua_pop(L, 1);").unwrap();
                        items.push(item);
                    }
                    let tuple_expr = if items.is_empty() {
                        "()".to_string()
                    } else if items.len() == 1 {
                        format!("({},)", items[0])
                    } else {
                        format!("({})", items.join(", "))
                    };
                    writeln!(out, "{pad}let {target} = {tuple_expr};").unwrap();
                }
                TypeDefKind::Variant(variant) => {
                    if variant.cases.is_empty() {
                        return Err("empty variant types are unsupported in Lua bindings".into());
                    }
                    let path = self.type_rust_path(&info.rust_module, id)?;
                    let type_name = self.resolve.types[id].name.as_deref().unwrap_or("variant");
                    let table = tg.fresh("tbl");
                    let tag_len = tg.fresh("tag_len");
                    let tag_ptr = tg.fresh("tag_ptr");
                    let tag = tg.fresh("tag");
                    writeln!(out, "{pad}if lua_istable(L, {lua_idx}) == 0 {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"expected table for variant\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                    writeln!(out, "{pad}let {table} = lua_absindex(L, {lua_idx});").unwrap();
                    writeln!(out, "{pad}lua_getfield(L, {table}, c\"tag\".as_ptr());").unwrap();
                    writeln!(out, "{pad}let mut {tag_len} = 0usize;").unwrap();
                    writeln!(
                        out,
                        "{pad}let {tag_ptr} = luaL_checklstring(L, -1, &mut {tag_len});"
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{pad}let {tag} = core::slice::from_raw_parts({tag_ptr} as *const u8, {tag_len});"
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{pad}let {target} = if {tag} == &b\"{}\"[..] {{",
                        variant.cases[0].name
                    )
                    .unwrap();
                    for (index, case) in variant.cases.iter().enumerate() {
                        if index > 0 {
                            writeln!(out, "{pad}}} else if {tag} == &b\"{}\"[..] {{", case.name)
                                .unwrap();
                        }
                        writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                        let rust_variant = case.name.to_upper_camel_case();
                        if let Some(payload_ty) = case.ty {
                            let payload = tg.fresh("v");
                            writeln!(
                                out,
                                "{pad}    lua_getfield(L, {table}, c\"value\".as_ptr());"
                            )
                            .unwrap();
                            self.emit_lua_to_rust_owned(
                                out,
                                tg,
                                "-1",
                                &payload,
                                payload_ty,
                                info,
                                indent + 4,
                            )?;
                            writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                            writeln!(out, "{pad}    {path}::{rust_variant}({payload})").unwrap();
                        } else {
                            writeln!(out, "{pad}    {path}::{rust_variant}").unwrap();
                        }
                    }
                    writeln!(out, "{pad}}} else {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"invalid tag for {type_name}\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}};").unwrap();
                }
                TypeDefKind::Result(result) => {
                    let result_ty = self.rust_owned_type(&info.rust_module, ty)?;
                    let table = tg.fresh("tbl");
                    let tag_len = tg.fresh("tag_len");
                    let tag_ptr = tg.fresh("tag_ptr");
                    let tag = tg.fresh("tag");
                    writeln!(out, "{pad}if lua_istable(L, {lua_idx}) == 0 {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"expected table for result\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}}").unwrap();
                    writeln!(out, "{pad}let {table} = lua_absindex(L, {lua_idx});").unwrap();
                    writeln!(out, "{pad}lua_getfield(L, {table}, c\"tag\".as_ptr());").unwrap();
                    writeln!(out, "{pad}let mut {tag_len} = 0usize;").unwrap();
                    writeln!(
                        out,
                        "{pad}let {tag_ptr} = luaL_checklstring(L, -1, &mut {tag_len});"
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{pad}let {tag} = core::slice::from_raw_parts({tag_ptr} as *const u8, {tag_len});"
                    )
                    .unwrap();
                    writeln!(
                        out,
                        "{pad}let {target}: {result_ty} = if {tag} == &b\"ok\"[..] {{"
                    )
                    .unwrap();
                    writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                    if let Some(ok_ty) = result.ok {
                        let ok_var = tg.fresh("ok");
                        writeln!(
                            out,
                            "{pad}    lua_getfield(L, {table}, c\"value\".as_ptr());"
                        )
                        .unwrap();
                        self.emit_lua_to_rust_owned(
                            out,
                            tg,
                            "-1",
                            &ok_var,
                            ok_ty,
                            info,
                            indent + 4,
                        )?;
                        writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                        writeln!(out, "{pad}    Ok({ok_var})").unwrap();
                    } else {
                        writeln!(out, "{pad}    Ok(())").unwrap();
                    }
                    writeln!(out, "{pad}}} else if {tag} == &b\"err\"[..] {{").unwrap();
                    writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                    if let Some(err_ty) = result.err {
                        let err_var = tg.fresh("err");
                        writeln!(
                            out,
                            "{pad}    lua_getfield(L, {table}, c\"value\".as_ptr());"
                        )
                        .unwrap();
                        self.emit_lua_to_rust_owned(
                            out,
                            tg,
                            "-1",
                            &err_var,
                            err_ty,
                            info,
                            indent + 4,
                        )?;
                        writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                        writeln!(out, "{pad}    Err({err_var})").unwrap();
                    } else {
                        writeln!(out, "{pad}    Err(())").unwrap();
                    }
                    writeln!(out, "{pad}}} else {{").unwrap();
                    writeln!(
                        out,
                        "{pad}    return luaL_error(L, c\"invalid result tag (expected ok or err)\".as_ptr());"
                    )
                    .unwrap();
                    writeln!(out, "{pad}}};").unwrap();
                }
                other => return Err(unsupported_type_message(other)),
            },
        }
        Ok(())
    }

    fn borrow_adapter_expr(
        &self,
        expr: &str,
        ty: Type,
        info: &InterfaceInfo<'_>,
        tg: &mut TempGen,
    ) -> Result<String, String> {
        if self.type_is_string(ty) {
            return Ok(format!("({expr}).as_str()"));
        }
        if self.effective_list_element(ty).is_some() {
            return Ok(format!("({expr}).as_slice()"));
        }
        match ty {
            Type::Bool
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::S8
            | Type::S16
            | Type::S32
            | Type::S64
            | Type::F32
            | Type::F64
            | Type::Char => Ok(format!("*({expr})")),
            Type::String => Ok(format!("({expr}).as_str()")),
            Type::ErrorContext => {
                Err("unsupported WIT type `error-context` in Lua bindings".into())
            }
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                if typedef.name.is_some() {
                    return Ok(expr.to_string());
                }
                match &typedef.kind {
                    TypeDefKind::Type(inner) => self.borrow_adapter_expr(expr, *inner, info, tg),
                    TypeDefKind::Option(payload) => {
                        let v = tg.fresh("v");
                        let child = self.borrow_adapter_expr(&v, *payload, info, tg)?;
                        Ok(format!(
                            "match {expr} {{ Some({v}) => Some({child}), None => None }}"
                        ))
                    }
                    TypeDefKind::Result(result) => {
                        let ok_arm = if let Some(ok_ty) = result.ok {
                            let v = tg.fresh("v");
                            let child = self.borrow_adapter_expr(&v, ok_ty, info, tg)?;
                            format!("Ok({v}) => Ok({child})")
                        } else {
                            "Ok(_) => Ok(())".to_string()
                        };
                        let err_arm = if let Some(err_ty) = result.err {
                            let v = tg.fresh("v");
                            let child = self.borrow_adapter_expr(&v, err_ty, info, tg)?;
                            format!("Err({v}) => Err({child})")
                        } else {
                            "Err(_) => Err(())".to_string()
                        };
                        Ok(format!("match {expr} {{ {ok_arm}, {err_arm} }}"))
                    }
                    TypeDefKind::Tuple(tuple) => {
                        if tuple.types.is_empty() {
                            return Ok("()".to_string());
                        }
                        let mut parts = Vec::with_capacity(tuple.types.len());
                        for (index, element) in tuple.types.iter().enumerate() {
                            let child_ref = format!("&({expr}).{index}");
                            parts.push(self.borrow_adapter_expr(&child_ref, *element, info, tg)?);
                        }
                        if parts.len() == 1 {
                            Ok(format!("({},)", parts[0]))
                        } else {
                            Ok(format!("({})", parts.join(", ")))
                        }
                    }
                    TypeDefKind::List(_) => Ok(format!("({expr}).as_slice()")),
                    other => Err(unsupported_type_message(other)),
                }
            }
        }
    }

    fn emit_push_tagged_table(
        &self,
        out: &mut String,
        tag: &str,
        payload: Option<(&str, Type)>,
        indent: usize,
        info: &InterfaceInfo<'_>,
        field_keys: &HashMap<String, usize>,
        tg: &mut TempGen,
    ) -> Result<(), String> {
        let pad = " ".repeat(indent);
        writeln!(out, "{pad}lua_createtable(L, 0, 2);").unwrap();
        writeln!(out, "{pad}lua_pushstring(L, c\"tag\".as_ptr());").unwrap();
        writeln!(out, "{pad}lua_pushstring(L, c\"{tag}\".as_ptr());").unwrap();
        writeln!(out, "{pad}lua_rawset(L, -3);").unwrap();
        writeln!(out, "{pad}lua_pushstring(L, c\"value\".as_ptr());").unwrap();
        if let Some((value_expr, ty)) = payload {
            self.emit_push_value(out, value_expr, ty, indent, info, field_keys, tg)?;
        } else {
            writeln!(out, "{pad}lua_pushnil(L);").unwrap();
        }
        writeln!(out, "{pad}lua_rawset(L, -3);").unwrap();
        Ok(())
    }

    fn emit_push_value(
        &self,
        out: &mut String,
        expr: &str,
        ty: Type,
        indent: usize,
        info: &InterfaceInfo<'_>,
        field_keys: &HashMap<String, usize>,
        tg: &mut TempGen,
    ) -> Result<(), String> {
        let pad = " ".repeat(indent);
        match ty {
            Type::Bool => {
                writeln!(out, "{pad}lua_pushboolean(L, {expr} as c_int);").unwrap();
            }
            Type::F32 | Type::F64 => {
                writeln!(out, "{pad}lua_pushnumber(L, {expr} as f64);").unwrap();
            }
            Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::S8
            | Type::S16
            | Type::S32
            | Type::S64 => {
                writeln!(out, "{pad}lua_pushinteger(L, {expr} as i64);").unwrap();
            }
            Type::Char => {
                writeln!(out, "{pad}lua_pushinteger(L, {expr} as u32 as i64);").unwrap();
            }
            Type::String => {
                writeln!(
                    out,
                    "{pad}lua_pushlstring(L, {expr}.as_ptr() as *const c_char, {expr}.len());"
                )
                .unwrap();
            }
            Type::ErrorContext => {
                return Err("unsupported WIT type `error-context` in Lua bindings".into());
            }
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => {
                        self.emit_push_value(out, expr, *inner, indent, info, field_keys, tg)?;
                    }
                    TypeDefKind::Enum(_) => {
                        writeln!(out, "{pad}lua_pushinteger(L, {expr} as i64);").unwrap();
                    }
                    TypeDefKind::Flags(flags) => {
                        let _ = self.flags_repr(id, flags)?;
                        writeln!(out, "{pad}lua_pushinteger(L, {expr}.bits() as i64);").unwrap();
                    }
                    TypeDefKind::Record(record) => {
                        writeln!(out, "{pad}lua_createtable(L, 0, {});", record.fields.len())
                            .unwrap();
                        let field_indent = indent + 4;
                        let field_pad = " ".repeat(field_indent);
                        for field in &record.fields {
                            let field_name = field.name.to_snake_case();
                            if let Some(key_index) = field_keys.get(&field_name) {
                                writeln!(
                                    out,
                                    "{field_pad}lua_pushvalue(L, lua_upvalueindex({key_index}));"
                                )
                                .unwrap();
                            } else {
                                writeln!(
                                    out,
                                    "{field_pad}lua_pushstring(L, c\"{field_name}\".as_ptr());"
                                )
                                .unwrap();
                            }
                            let field_expr = format!("{expr}.{field_name}");
                            self.emit_push_value(
                                out,
                                &field_expr,
                                field.ty,
                                field_indent,
                                info,
                                field_keys,
                                tg,
                            )?;
                            writeln!(out, "{field_pad}lua_rawset(L, -3);").unwrap();
                        }
                        if self.record_is_vector_like(id) {
                            writeln!(
                                out,
                                "{pad}lua_getfield(L, LUA_REGISTRYINDEX, c\"{VECTOR_METATABLE_REGISTRY_KEY}\".as_ptr());"
                            )
                            .unwrap();
                            writeln!(out, "{pad}if lua_istable(L, -1) != 0 {{").unwrap();
                            writeln!(out, "{pad}    lua_setmetatable(L, -2);").unwrap();
                            writeln!(out, "{pad}}} else {{").unwrap();
                            writeln!(out, "{pad}    lua_pop(L, 1);").unwrap();
                            writeln!(out, "{pad}}}").unwrap();
                        }
                    }
                    TypeDefKind::Option(payload) => {
                        let v = tg.fresh("v");
                        writeln!(out, "{pad}match {expr} {{").unwrap();
                        writeln!(out, "{pad}    Some({v}) => {{").unwrap();
                        self.emit_push_value(out, &v, *payload, indent + 8, info, field_keys, tg)?;
                        writeln!(out, "{pad}    }},").unwrap();
                        writeln!(out, "{pad}    None => {{").unwrap();
                        writeln!(out, "{pad}        lua_pushnil(L);").unwrap();
                        writeln!(out, "{pad}    }},").unwrap();
                        writeln!(out, "{pad}}};").unwrap();
                    }
                    TypeDefKind::Result(result) => {
                        writeln!(out, "{pad}match {expr} {{").unwrap();
                        if let Some(ok_ty) = result.ok {
                            let v = tg.fresh("v");
                            writeln!(out, "{pad}    Ok({v}) => {{").unwrap();
                            self.emit_push_tagged_table(
                                out,
                                "ok",
                                Some((&v, ok_ty)),
                                indent + 8,
                                info,
                                field_keys,
                                tg,
                            )?;
                            writeln!(out, "{pad}    }},").unwrap();
                        } else {
                            writeln!(out, "{pad}    Ok(_) => {{").unwrap();
                            self.emit_push_tagged_table(
                                out,
                                "ok",
                                None,
                                indent + 8,
                                info,
                                field_keys,
                                tg,
                            )?;
                            writeln!(out, "{pad}    }},").unwrap();
                        }
                        if let Some(err_ty) = result.err {
                            let v = tg.fresh("v");
                            writeln!(out, "{pad}    Err({v}) => {{").unwrap();
                            self.emit_push_tagged_table(
                                out,
                                "err",
                                Some((&v, err_ty)),
                                indent + 8,
                                info,
                                field_keys,
                                tg,
                            )?;
                            writeln!(out, "{pad}    }},").unwrap();
                        } else {
                            writeln!(out, "{pad}    Err(_) => {{").unwrap();
                            self.emit_push_tagged_table(
                                out,
                                "err",
                                None,
                                indent + 8,
                                info,
                                field_keys,
                                tg,
                            )?;
                            writeln!(out, "{pad}    }},").unwrap();
                        }
                        writeln!(out, "{pad}}};").unwrap();
                    }
                    TypeDefKind::List(element) => {
                        let list = tg.fresh("list");
                        let idx = tg.fresh("i");
                        let v = tg.fresh("v");
                        writeln!(out, "{pad}let {list} = {expr};").unwrap();
                        writeln!(out, "{pad}lua_createtable(L, {list}.len() as c_int, 0);")
                            .unwrap();
                        writeln!(
                            out,
                            "{pad}for ({idx}, {v}) in {list}.into_iter().enumerate() {{"
                        )
                        .unwrap();
                        self.emit_push_value(out, &v, *element, indent + 4, info, field_keys, tg)?;
                        writeln!(
                            out,
                            "{pad}    lua_rawseti(L, -2, ({idx} + 1) as lua_Integer);"
                        )
                        .unwrap();
                        writeln!(out, "{pad}}}").unwrap();
                    }
                    TypeDefKind::Tuple(tuple) => {
                        writeln!(out, "{pad}lua_createtable(L, {}, 0);", tuple.types.len())
                            .unwrap();
                        for (index, element) in tuple.types.iter().enumerate() {
                            let field_expr = format!("{expr}.{index}");
                            self.emit_push_value(
                                out,
                                &field_expr,
                                *element,
                                indent,
                                info,
                                field_keys,
                                tg,
                            )?;
                            writeln!(
                                out,
                                "{pad}lua_rawseti(L, -2, {} as lua_Integer);",
                                index + 1
                            )
                            .unwrap();
                        }
                    }
                    TypeDefKind::Variant(variant) => {
                        let path = self.type_rust_path(&info.rust_module, id)?;
                        writeln!(out, "{pad}match {expr} {{").unwrap();
                        for case in &variant.cases {
                            let rust_variant = case.name.to_upper_camel_case();
                            if let Some(payload_ty) = case.ty {
                                let v = tg.fresh("v");
                                writeln!(out, "{pad}    {path}::{rust_variant}({v}) => {{")
                                    .unwrap();
                                self.emit_push_tagged_table(
                                    out,
                                    &case.name,
                                    Some((&v, payload_ty)),
                                    indent + 8,
                                    info,
                                    field_keys,
                                    tg,
                                )?;
                                writeln!(out, "{pad}    }},").unwrap();
                            } else {
                                writeln!(out, "{pad}    {path}::{rust_variant} => {{").unwrap();
                                self.emit_push_tagged_table(
                                    out,
                                    &case.name,
                                    None,
                                    indent + 8,
                                    info,
                                    field_keys,
                                    tg,
                                )?;
                                writeln!(out, "{pad}    }},").unwrap();
                            }
                        }
                        writeln!(out, "{pad}}};").unwrap();
                    }
                    other => return Err(unsupported_type_message(other)),
                }
            }
        }
        Ok(())
    }

    fn collect_record_leaf_paths(
        &self,
        ty: Type,
        prefix: &str,
        out: &mut Vec<(String, String)>,
    ) -> Result<(), String> {
        match ty {
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => self.collect_record_leaf_paths(*inner, prefix, out),
                    TypeDefKind::Record(record) => {
                        for field in &record.fields {
                            let field_name = field.name.to_snake_case();
                            let path = if prefix.is_empty() {
                                field_name
                            } else {
                                format!("{prefix}.{field_name}")
                            };
                            self.collect_record_leaf_paths(field.ty, &path, out)?;
                        }
                        Ok(())
                    }
                    _ => {
                        let lua_ty = self.lua_type(ty)?;
                        out.push((prefix.to_string(), lua_ty));
                        Ok(())
                    }
                }
            }
            _ => {
                let lua_ty = self.lua_type(ty)?;
                out.push((prefix.to_string(), lua_ty));
                Ok(())
            }
        }
    }

    fn emit_lua_types(&self, interfaces: &[InterfaceInfo<'_>]) -> Result<String, String> {
        let mut out = String::from(
            "---@meta\n-- Auto-generated by luamagnetar-wit-lua. Do not edit.\n\n\
             -- Lua type mapping conventions:\n\
             --   list<T>        -> sequence table (1..n) of T\n\
             --   tuple<...>     -> sequence table (1..n) of the tuple elements\n\
             --   option<T>      -> value of T or nil\n\
             --   variant        -> { tag = \"<case-name>\", value = <payload or nil> }\n\
             --   result<ok,err> -> { tag = \"ok\" | \"err\", value = <payload or nil> }\n\
             --   flags          -> integer bitmask\n\
             --   char           -> integer Unicode codepoint\n\
             --   vector records -> tables with numeric x/y fields receive the metatable set by Bot.set_vector_metatable\n\n",
        );

        for info in interfaces {
            for (name, id) in &info.iface.types {
                let typedef = &self.resolve.types[*id];
                let TypeDefKind::Enum(enum_) = &typedef.kind else {
                    continue;
                };
                emit_docs(&mut out, &typedef.docs, "");
                let type_name = name.to_upper_camel_case();
                writeln!(out, "---@enum {type_name}").unwrap();
                writeln!(out, "local {type_name} = {{").unwrap();
                for (index, case) in enum_.cases.iter().enumerate() {
                    emit_docs(&mut out, &case.docs, "\t");
                    let variant = case.name.to_shouty_snake_case();
                    writeln!(out, "\t{variant} = {index},").unwrap();
                }
                writeln!(out, "}}\n").unwrap();
            }

            for (name, id) in &info.iface.types {
                let typedef = &self.resolve.types[*id];
                let TypeDefKind::Flags(flags) = &typedef.kind else {
                    continue;
                };
                let _ = self.flags_repr(*id, flags)?;
                emit_docs(&mut out, &typedef.docs, "");
                let type_name = name.to_upper_camel_case();
                let mut bit_docs = Vec::new();
                for (index, flag) in flags.flags.iter().enumerate() {
                    bit_docs.push(format!("`{}` = bit {index}", flag.name));
                }
                writeln!(
                    out,
                    "--- `{type_name}` is an integer bitmask; flags: {}.",
                    bit_docs.join(", ")
                )
                .unwrap();
                writeln!(out, "---@alias {type_name} integer").unwrap();
                writeln!(out).unwrap();
            }

            let has_vector = self.interface_has_vector_record(info);
            for (name, id) in &info.iface.types {
                let typedef = &self.resolve.types[*id];
                let TypeDefKind::Record(record) = &typedef.kind else {
                    continue;
                };
                emit_docs(&mut out, &typedef.docs, "");
                let type_name = name.to_upper_camel_case();
                if has_vector && name.as_str() != "vector" && self.record_is_vector_like(*id) {
                    writeln!(out, "---@class {type_name} : Vector").unwrap();
                } else {
                    writeln!(out, "---@class {type_name}").unwrap();
                }
                for field in &record.fields {
                    let field_name = field.name.to_snake_case();
                    let lua_ty = self.lua_type(field.ty)?;
                    let summary = doc_summary(&field.docs);
                    if summary.is_empty() {
                        writeln!(out, "---@field {field_name} {lua_ty}").unwrap();
                    } else {
                        writeln!(out, "---@field {field_name} {lua_ty} {summary}").unwrap();
                    }
                }
                writeln!(out).unwrap();
            }

            for (name, id) in &info.iface.types {
                let typedef = &self.resolve.types[*id];
                let TypeDefKind::Variant(variant) = &typedef.kind else {
                    continue;
                };
                emit_docs(&mut out, &typedef.docs, "");
                let type_name = name.to_upper_camel_case();
                let tags: Vec<String> = variant
                    .cases
                    .iter()
                    .map(|case| format!("\"{}\"", case.name))
                    .collect();
                let mut cases = Vec::new();
                for case in &variant.cases {
                    if let Some(ty) = case.ty {
                        cases.push(format!("`{}` ({})", case.name, self.lua_type(ty)?));
                    } else {
                        cases.push(format!("`{}`", case.name));
                    }
                }
                writeln!(
                    out,
                    "--- Tagged variant table: `{{ tag = \"<case-name>\", value = <payload or nil> }}`."
                )
                .unwrap();
                writeln!(out, "--- Cases: {}.", cases.join(", ")).unwrap();
                writeln!(out, "---@class {type_name}").unwrap();
                writeln!(out, "---@field tag string One of: {}.", tags.join(" | ")).unwrap();
                writeln!(
                    out,
                    "---@field value? any Payload for the tagged case; nil for unit cases."
                )
                .unwrap();
                writeln!(out).unwrap();
            }

            emit_docs(&mut out, &info.iface.docs, "");
            writeln!(out, "---@class {}_api", info.global_name).unwrap();
            for (name, id) in &info.iface.types {
                if matches!(self.resolve.types[*id].kind, TypeDefKind::Enum(_)) {
                    let type_name = name.to_upper_camel_case();
                    writeln!(out, "---@field {type_name} {type_name}").unwrap();
                }
            }
            writeln!(out, "{} = {{}}\n", info.global_name).unwrap();

            for function in info.iface.functions.values() {
                emit_docs(&mut out, &function.docs, "");
                let mut params = Vec::new();
                for param in &function.params {
                    let param_name = param.name.to_snake_case();
                    let lua_ty = self.lua_type(param.ty)?;
                    writeln!(out, "---@param {param_name} {lua_ty}").unwrap();
                    params.push(param_name);
                }
                if let Some(result) = function.result {
                    let lua_ty = self.lua_type(result)?;
                    writeln!(out, "---@return {lua_ty}").unwrap();
                }
                let name = function.name.to_snake_case();
                writeln!(
                    out,
                    "function {}.{name}({}) end\n",
                    info.global_name,
                    params.join(", ")
                )
                .unwrap();

                if self.is_record_return(function) {
                    let result = function.result.unwrap();
                    let mut leaves = Vec::new();
                    self.collect_record_leaf_paths(result, "", &mut leaves)?;
                    let paths: Vec<&str> = leaves.iter().map(|(path, _)| path.as_str()).collect();
                    let order_note = if paths.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", paths.join(", "))
                    };
                    emit_docs(&mut out, &function.docs, "");
                    writeln!(
                        out,
                        "--- Flattened variant of `{name}`: returns record leaves in depth-first field order{order_note}."
                    )
                    .unwrap();
                    for (param_name, param) in params.iter().zip(&function.params) {
                        let lua_ty = self.lua_type(param.ty)?;
                        writeln!(out, "---@param {param_name} {lua_ty}").unwrap();
                    }
                    for (_, lua_ty) in &leaves {
                        writeln!(out, "---@return {lua_ty}").unwrap();
                    }
                    writeln!(
                        out,
                        "function {}.{name}_flat({}) end\n",
                        info.global_name,
                        params.join(", ")
                    )
                    .unwrap();
                }
            }
        }

        out.push_str(LUA_RUNTIME_API_DOCS);
        out.push_str(LUA_ENTRYPOINT_DOCS);
        Ok(out)
    }

    fn lua_type(&self, ty: Type) -> Result<String, String> {
        Ok(match ty {
            Type::Bool => "boolean".to_string(),
            Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::S8
            | Type::S16
            | Type::S32
            | Type::S64
            | Type::Char => "integer".to_string(),
            Type::F32 | Type::F64 => "number".to_string(),
            Type::String => "string".to_string(),
            Type::ErrorContext => {
                return Err("unsupported WIT type `error-context` in Lua type mapping".into());
            }
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => self.lua_type(*inner)?,
                    TypeDefKind::Enum(_) | TypeDefKind::Record(_) => typedef
                        .name
                        .as_deref()
                        .ok_or_else(|| "anonymous named type in WIT interface".to_string())?
                        .to_upper_camel_case(),
                    TypeDefKind::Variant(_) => match typedef.name.as_deref() {
                        Some(name) => name.to_upper_camel_case(),
                        None => "table".to_string(),
                    },
                    TypeDefKind::Flags(_) => "integer".to_string(),
                    TypeDefKind::Option(payload) => {
                        let inner = self.lua_type(*payload)?;
                        if inner.contains('|') {
                            format!("({inner})|nil")
                        } else {
                            format!("{inner}|nil")
                        }
                    }
                    TypeDefKind::List(element) => {
                        let inner = self.lua_type(*element)?;
                        if inner.contains('|') {
                            format!("({inner})[]")
                        } else {
                            format!("{inner}[]")
                        }
                    }
                    TypeDefKind::Tuple(tuple) => {
                        if tuple.types.is_empty() {
                            "table".to_string()
                        } else {
                            let mut parts = Vec::with_capacity(tuple.types.len());
                            for element in &tuple.types {
                                parts.push(self.lua_type(*element)?);
                            }
                            format!("table<integer, {}>", parts.join("|"))
                        }
                    }
                    TypeDefKind::Result(_) => "table".to_string(),
                    other => return Err(unsupported_type_message(other)),
                }
            }
        })
    }
}

fn unsupported_type_message(kind: &TypeDefKind) -> String {
    match kind {
        TypeDefKind::Resource | TypeDefKind::Handle(_) => format!(
            "unsupported WIT resource/handle type `{}` in Lua bindings",
            kind.as_str()
        ),
        TypeDefKind::Future(_) => "unsupported WIT future type in Lua bindings".to_string(),
        TypeDefKind::Stream(_) => "unsupported WIT stream type in Lua bindings".to_string(),
        TypeDefKind::Map(_, _) => "unsupported WIT map type in Lua bindings".to_string(),
        TypeDefKind::FixedLengthList(..) => {
            "unsupported WIT fixed-length list type in Lua bindings".to_string()
        }
        _ => format!("unsupported WIT type `{}` in Lua bindings", kind.as_str()),
    }
}

fn rust_primitive(ty: Type) -> Option<&'static str> {
    Some(match ty {
        Type::Bool => "bool",
        Type::U8 => "u8",
        Type::U16 => "u16",
        Type::U32 => "u32",
        Type::U64 => "u64",
        Type::S8 => "i8",
        Type::S16 => "i16",
        Type::S32 => "i32",
        Type::S64 => "i64",
        Type::F32 => "f32",
        Type::F64 => "f64",
        _ => return None,
    })
}

fn emit_docs(out: &mut String, docs: &Docs, indent: &str) {
    let Some(contents) = docs.contents.as_deref() else {
        return;
    };
    for line in contents.split('\n') {
        if line.is_empty() {
            writeln!(out, "{indent}---").unwrap();
        } else {
            writeln!(out, "{indent}--- {line}").unwrap();
        }
    }
}

fn doc_summary(docs: &Docs) -> String {
    docs.contents
        .as_deref()
        .map(|contents| {
            contents
                .split('\n')
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_bridge_and_types_from_world_imports() {
        let mut resolve = Resolve::default();
        let package = resolve
            .push_str(
                "test.wit",
                r#"
                    package example:bot;

                    interface io {
                        enum craft-type {
                            ship,
                            missile,
                        }

                        record position {
                            /// X coordinate.
                            x: f64,
                            y: f64,
                        }

                        /// Returns the craft position.
                        get-position: func() -> position;

                        /// Sets thrust.
                        set-thrust: func(id: u8, value: f32);
                    }

                    interface unused {
                        unused: func();
                    }

                    world bot {
                        import io;
                        export tick: func();
                    }
                "#,
            )
            .unwrap();

        let generated = generate_from_resolve(&resolve, package, "bot").unwrap();

        assert!(generated.rust_bridge.contains("l_Bot_get_position"));
        assert!(
            generated
                .rust_bridge
                .contains("crate::example::bot::io::get_position()")
        );
        assert!(
            generated
                .rust_bridge
                .contains("lua_pushnumber(L, r.x as f64);")
        );
        assert!(
            generated
                .rust_bridge
                .contains("lua_pushvalue(L, lua_upvalueindex(1));")
        );
        assert!(generated.rust_bridge.contains("lua_rawset(L, -3);"));
        assert!(
            !generated
                .rust_bridge
                .contains("lua_setfield(L, -2, c\"x\".as_ptr())")
        );
        assert!(
            generated
                .rust_bridge
                .contains("lua_pushstring(L, c\"x\".as_ptr());")
        );
        assert!(
            generated
                .rust_bridge
                .contains("lua_pushstring(L, c\"y\".as_ptr());")
        );
        assert!(
            generated
                .rust_bridge
                .contains("lua_pushcclosure(L, l_Bot_get_position, 2);")
        );
        assert!(
            generated
                .rust_bridge
                .contains("lua_pushcclosure(L, l_Bot_set_thrust, 0);")
        );
        assert!(generated.rust_bridge.contains("fn l_Bot_get_position_flat"));
        assert!(
            generated
                .rust_bridge
                .contains("lua_pushcclosure(L, l_Bot_get_position_flat, 0);")
        );
        assert!(
            generated
                .rust_bridge
                .contains("lua_setfield(L, -2, c\"get_position_flat\".as_ptr());")
        );
        assert!(!generated.rust_bridge.contains("fn l_Bot_set_thrust_flat"));
        assert!(!generated.rust_bridge.contains("fn l_Bot_get_type_flat"));
        assert!(generated.rust_bridge.contains("pub unsafe fn register_Bot"));
        assert!(!generated.rust_bridge.contains("unused"));

        assert!(generated.lua_types.contains("---@enum CraftType"));
        assert!(generated.lua_types.contains("---@class Position"));
        assert!(
            generated
                .lua_types
                .contains("---@field x number X coordinate.")
        );
        assert!(
            generated
                .lua_types
                .contains("--- Returns the craft position.")
        );
        assert!(
            generated
                .lua_types
                .contains("function Bot.get_position_flat() end")
        );
        assert!(generated.lua_types.contains("depth-first field order"));
        assert!(!generated.lua_types.contains("unused"));

        let flat_start = generated
            .lua_types
            .find("--- Flattened variant of `get_position`")
            .unwrap();
        let flat_end = generated.lua_types[flat_start..]
            .find("function Bot.get_position_flat() end")
            .unwrap()
            + flat_start;
        let flat_docs = &generated.lua_types[flat_start..flat_end];
        let returns: Vec<&str> = flat_docs
            .lines()
            .filter_map(|line| line.strip_prefix("---@return "))
            .collect();
        assert_eq!(returns, vec!["number", "number"]);
    }

    #[test]
    fn generates_flat_bindings_for_nested_records_and_aliases() {
        let mut resolve = Resolve::default();
        let package = resolve
            .push_str(
                "test.wit",
                r#"
                    package example:bot;

                    interface io {
                        enum kind {
                            fast,
                            slow,
                        }

                        record point {
                            x: f64,
                            y: f64,
                        }

                        record nested {
                            origin: point,
                            label: string,
                            category: kind,
                            active: bool,
                            count: u32,
                        }

                        type nested-alias = nested;

                        record segment {
                            start: point,
                            end: point,
                        }

                        record wrapper {
                            inner: nested-alias,
                            span: segment,
                            note: string,
                        }

                        type wrapper-alias = wrapper;

                        get-wrapper: func(flag: bool) -> wrapper-alias;
                        get-kind: func() -> kind;
                        set-only: func(value: u32);
                    }

                    world bot {
                        import io;
                    }
                "#,
            )
            .unwrap();

        let generated = generate_from_resolve(&resolve, package, "bot").unwrap();
        let bridge = &generated.rust_bridge;

        assert!(bridge.contains("fn l_Bot_get_wrapper_flat"));
        assert!(bridge.contains("fn l_Bot_get_wrapper("));
        assert!(!bridge.contains("fn l_Bot_get_kind_flat"));
        assert!(!bridge.contains("fn l_Bot_set_only_flat"));
        assert!(bridge.contains("lua_pushcclosure(L, l_Bot_get_wrapper_flat, 0);"));
        assert!(bridge.contains("lua_setfield(L, -2, c\"get_wrapper_flat\".as_ptr());"));

        let flat_start = bridge.find("fn l_Bot_get_wrapper_flat").unwrap();
        let flat_tail = &bridge[flat_start..];
        let flat_end = flat_tail.find("\n}\n").unwrap();
        let flat_body = &flat_tail[..flat_end];
        assert!(flat_body.contains("let a1 = lua_toboolean(L, 1) != 0;"));
        assert!(flat_body.contains("let r = crate::example::bot::io::get_wrapper(a1);"));
        assert!(flat_body.contains("        11\n"));
        assert!(!flat_body.contains("lua_upvalueindex"));
        assert!(!flat_body.contains("lua_setfield"));

        let wrapper_start = bridge.find("fn l_Bot_get_wrapper(").unwrap();
        let wrapper_end = bridge.find("fn l_Bot_get_wrapper_flat(").unwrap();
        let wrapper_body = &bridge[wrapper_start..wrapper_end];
        assert!(!wrapper_body.contains("lua_setfield"));
        assert_eq!(wrapper_body.matches("lua_rawset(L, -3);").count(), 16);
        assert_eq!(
            wrapper_body
                .matches("lua_pushvalue(L, lua_upvalueindex(1));")
                .count(),
            1
        );
        assert_eq!(
            wrapper_body
                .matches("lua_pushvalue(L, lua_upvalueindex(3));")
                .count(),
            3
        );
        assert_eq!(
            wrapper_body
                .matches("lua_pushvalue(L, lua_upvalueindex(4));")
                .count(),
            3
        );
        assert!(wrapper_body.contains("lua_pushvalue(L, lua_upvalueindex(12));"));

        let register_start = bridge.find("pub unsafe fn register_Bot").unwrap();
        let register = &bridge[register_start..];
        let expected_keys = [
            "inner", "origin", "x", "y", "label", "category", "active", "count", "span", "start",
            "end", "note",
        ];
        let mut key_cursor = 0;
        for key in expected_keys {
            let needle = format!("lua_pushstring(L, c\"{key}\".as_ptr());");
            let found = register[key_cursor..]
                .find(&needle)
                .unwrap_or_else(|| panic!("missing cached field key push: {key}"));
            key_cursor += found + needle.len();
        }
        assert_eq!(
            register
                .matches("lua_pushstring(L, c\"x\".as_ptr());")
                .count(),
            1
        );
        let wrapper_closure = register
            .find("lua_pushcclosure(L, l_Bot_get_wrapper, 12);")
            .unwrap();
        assert!(wrapper_closure > key_cursor);
        assert!(register.contains("lua_pushcclosure(L, l_Bot_get_wrapper_flat, 0);"));
        assert!(register.contains("lua_pushcclosure(L, l_Bot_get_kind, 0);"));
        assert!(register.contains("lua_pushcclosure(L, l_Bot_set_only, 0);"));

        let ordered_pushes = [
            "lua_pushnumber(L, r.inner.origin.x as f64);",
            "lua_pushnumber(L, r.inner.origin.y as f64);",
            "lua_pushlstring(L, r.inner.label.as_ptr() as *const c_char, r.inner.label.len());",
            "lua_pushinteger(L, r.inner.category as i64);",
            "lua_pushboolean(L, r.inner.active as c_int);",
            "lua_pushinteger(L, r.inner.count as i64);",
            "lua_pushnumber(L, r.span.start.x as f64);",
            "lua_pushnumber(L, r.span.start.y as f64);",
            "lua_pushnumber(L, r.span.end.x as f64);",
            "lua_pushnumber(L, r.span.end.y as f64);",
            "lua_pushlstring(L, r.note.as_ptr() as *const c_char, r.note.len());",
        ];
        let mut cursor = 0;
        for expected in ordered_pushes {
            let found = flat_body[cursor..]
                .find(expected)
                .unwrap_or_else(|| panic!("missing flat push in order: {expected}"));
            cursor += found + expected.len();
        }

        assert!(
            generated
                .lua_types
                .contains("function Bot.get_wrapper_flat(flag) end")
        );
        assert!(!generated.lua_types.contains("function Bot.get_kind_flat"));
        assert!(!generated.lua_types.contains("function Bot.set_only_flat"));
        assert!(generated.lua_types.contains("---@param flag boolean"));

        let flat_doc_start = generated
            .lua_types
            .find("--- Flattened variant of `get_wrapper`")
            .unwrap();
        let flat_doc_end = generated.lua_types[flat_doc_start..]
            .find("function Bot.get_wrapper_flat(flag) end")
            .unwrap()
            + flat_doc_start;
        let flat_docs = &generated.lua_types[flat_doc_start..flat_doc_end];
        assert!(flat_docs.contains("depth-first field order"));
        assert!(flat_docs.contains(
            "inner.origin.x, inner.origin.y, inner.label, inner.category, inner.active, inner.count, span.start.x, span.start.y, span.end.x, span.end.y, note"
        ));
        let returns: Vec<&str> = flat_docs
            .lines()
            .filter_map(|line| line.strip_prefix("---@return "))
            .collect();
        assert_eq!(
            returns,
            vec![
                "number", "number", "string", "Kind", "boolean", "integer", "number", "number",
                "number", "number", "string",
            ]
        );
    }

    #[test]
    fn rejects_invalid_enum_discriminants_in_bridge() {
        let mut resolve = Resolve::default();
        let package = resolve
            .push_str(
                "test.wit",
                r#"
                    package example:bot;

                    interface io {
                        enum mode { on, off }
                        set-mode: func(mode: mode);
                    }

                    world bot {
                        import io;
                    }
                "#,
            )
            .unwrap();

        let generated = generate_from_resolve(&resolve, package, "bot").unwrap();
        assert!(
            generated
                .rust_bridge
                .contains("0 => crate::example::bot::io::Mode::On,")
        );
        assert!(generated.rust_bridge.contains("invalid value for Mode"));
        assert!(!generated.rust_bridge.contains("transmute"));
    }

    fn compound_wit() -> &'static str {
        r#"
            package example:bot;

            interface io {
                flags perms {
                    read,
                    write,
                    exec,
                }

                enum kind {
                    fast,
                    slow,
                }

                record point {
                    x: f64,
                    y: f64,
                }

                record config {
                    name: string,
                    tags: list<string>,
                    point: point,
                    opt: option<u32>,
                    kind: kind,
                }

                variant shape {
                    none,
                    point(point),
                    text(string),
                    config(config),
                }

                type pair = tuple<u32, string, point>;
                type maybe-shape = option<shape>;
                type op = result<point, string>;
                type points = list<point>;
                type config-alias = config;
                type num-alias = u32;

                /// Takes a config.
                take-config: func(c: config) -> config;
                take-list: func(xs: list<u32>) -> list<string>;
                take-opt: func(x: option<u32>) -> option<string>;
                take-tuple: func(p: pair) -> tuple<u8, point>;
                take-variant: func(v: shape) -> shape;
                take-result: func(r: op) -> result<u32, string>;
                take-flags: func(f: perms) -> perms;
                take-alias: func(c: config-alias) -> config-alias;
                take-inline: func(xs: list<u32>, o: option<string>, t: tuple<u32, string>, r: result<u32, string>) -> list<u32>;
                take-char: func(c: char) -> char;
                take-nested: func(xs: list<list<u32>>) -> list<option<string>>;
                take-named-list: func(p: points) -> points;
                take-named-opt: func(m: maybe-shape) -> maybe-shape;
                take-num-alias: func(n: num-alias) -> num-alias;
                take-opt-record: func(o: option<config>) -> option<config>;
                take-result-nested: func(r: result<list<string>, option<u32>>) -> result<list<string>, option<u32>>;
                take-flags-nested: func(xs: list<perms>) -> list<perms>;
            }

            /// Bot world.
            world bot {
                import io;
            }
        "#
    }

    #[test]
    fn generates_compound_type_conversions_and_docs() {
        let mut resolve = Resolve::default();
        let package = resolve.push_str("test.wit", compound_wit()).unwrap();
        let generated = generate_from_resolve(&resolve, package, "bot").unwrap();
        let bridge = &generated.rust_bridge;
        let types = &generated.lua_types;

        // Record parameters walk Lua tables and build owned structs.
        assert!(bridge.contains("if lua_istable(L, 1) == 0 {"));
        assert!(bridge.contains("expected table for record `config`"));
        assert!(bridge.contains("lua_getfield(L, tbl0, c\"name\".as_ptr());"));
        assert!(bridge.contains("lua_getfield(L, tbl0, c\"tags\".as_ptr());"));
        assert!(bridge.contains("crate::example::bot::io::Point {"));
        assert!(bridge.contains("crate::example::bot::io::Config {"));
        assert!(bridge.contains("lua_pop(L, 1);"));
        assert!(bridge.contains("take_config(&a1)"));

        // Lists use sequence tables 1..n and Vec<T>.
        assert!(bridge.contains("lua_rawlen(L, tbl0) as usize"));
        assert!(bridge.contains("lua_rawgeti(L, tbl0, i3 as lua_Integer);"));
        assert!(bridge.contains("Vec::with_capacity(len1)"));
        assert!(bridge.contains("take_list(a1.as_slice())"));
        // List returns build an array table with lua_rawseti.
        assert!(bridge.contains("lua_createtable(L, list5.len() as c_int, 0);"));
        assert!(bridge.contains("lua_rawseti(L, -2, (i6 + 1) as lua_Integer);"));
        assert!(bridge.contains("lua_pushlstring(L, v7.as_ptr() as *const c_char, v7.len());"));

        // Options use nil <-> None/Some.
        assert!(bridge.contains("if lua_isnoneornil(L, 1) != 0 {"));
        assert!(bridge.contains("Some(opt0)"));
        assert!(bridge.contains("lua_pushnil(L);"));
        assert!(bridge.contains("take_opt(a1)"));

        // Tuples use sequence tables and tuple construction/destructuring.
        assert!(bridge.contains("expected tuple of length 3"));
        assert!(bridge.contains("let a1 = (item2, item3, item4);"));
        assert!(bridge.contains("take_tuple(&a1)"));
        assert!(bridge.contains("lua_rawseti(L, -2, 1 as lua_Integer);"));
        assert!(bridge.contains("lua_rawseti(L, -2, 2 as lua_Integer);"));

        // Variants use tagged tables with original WIT case names.
        assert!(bridge.contains("tag3 == &b\"none\"[..]"));
        assert!(bridge.contains("crate::example::bot::io::Shape::None"));
        assert!(bridge.contains("crate::example::bot::io::Shape::Point(v5)"));
        assert!(bridge.contains("crate::example::bot::io::Shape::Text("));
        assert!(bridge.contains("crate::example::bot::io::Shape::Config("));
        assert!(bridge.contains("lua_pushstring(L, c\"tag\".as_ptr());"));
        assert!(bridge.contains("lua_pushstring(L, c\"value\".as_ptr());"));
        assert!(bridge.contains("lua_pushstring(L, c\"point\".as_ptr());"));
        assert!(bridge.contains("invalid tag for shape"));
        assert!(bridge.contains("take_variant(&a1)"));

        // Results use the same tagged-table convention with ok/err tags.
        assert!(bridge.contains("tag3 == &b\"ok\"[..]"));
        assert!(bridge.contains("tag3 == &b\"err\"[..]"));
        assert!(bridge.contains("Ok(ok"));
        assert!(bridge.contains("Err(err"));
        assert!(bridge.contains("lua_pushstring(L, c\"ok\".as_ptr());"));
        assert!(bridge.contains("lua_pushstring(L, c\"err\".as_ptr());"));
        assert!(bridge.contains("invalid result tag (expected ok or err)"));
        assert!(bridge.contains("take_result(&a1)"));

        // Flags use integer bitmasks with bitflags-compatible conversions.
        assert!(bridge.contains(
            "let a1 = crate::example::bot::io::Perms::from_bits_retain(((luaL_checkinteger(L, 1) as u64) & 7u64) as u8);"
        ));
        assert!(bridge.contains(".bits() as i64"));
        assert!(bridge.contains("take_flags(a1)"));
        assert!(
            bridge.contains("from_bits_retain(((luaL_checkinteger(L, -1) as u64) & 7u64) as u8)")
        );

        // Aliases route through the underlying representation and borrow rules.
        assert!(bridge.contains("take_alias(&a1)"));
        assert!(bridge.contains("take_num_alias(a1)"));
        assert!(bridge.contains("take_named_list(a1.as_slice())"));
        assert!(bridge.contains("take_named_opt(&a1)"));
        assert!(bridge.contains("take_flags_nested(a1.as_slice())"));

        // Inline compound parameters use the borrowed wit-bindgen shapes.
        assert!(bridge.contains("take_inline(a1.as_slice(), a2_arg, a3_arg, a4_arg)"));
        assert!(bridge.contains("let a2_arg = match &a2 {"));
        assert!(bridge.contains(".as_str()"));
        assert!(bridge.contains("let a3_arg = ("));
        assert!(bridge.contains("let a4_arg = match &a4 {"));
        assert!(bridge.contains("take_nested(a1.as_slice())"));
        assert!(bridge.contains("take_opt_record(a1_arg)"));
        assert!(bridge.contains("take_result_nested(a1_arg)"));

        // Char is represented as an integer Unicode codepoint.
        assert!(
            bridge.contains("let a1 = match u32::try_from(ch0).ok().and_then(char::from_u32) {")
        );
        assert!(bridge.contains("invalid char codepoint"));
        assert!(bridge.contains("lua_pushinteger(L, r as u32 as i64);"));
        assert!(bridge.contains("take_char(a1)"));

        // Record return field keys are cached, including fields nested in compounds.
        assert!(bridge.contains("lua_pushvalue(L, lua_upvalueindex(1));"));
        assert!(bridge.contains("lua_pushcclosure(L, l_Bot_take_config, 7);"));
        assert!(bridge.contains("lua_pushcclosure(L, l_Bot_take_config_flat, 0);"));

        // LuaLS docs include the convention note, compound mappings, and class docs.
        assert!(types.contains("-- Lua type mapping conventions:"));
        assert!(types.contains("--   list<T>        -> sequence table (1..n) of T"));
        assert!(
            types.contains("--   tuple<...>     -> sequence table (1..n) of the tuple elements")
        );
        assert!(types.contains("--   option<T>      -> value of T or nil"));
        assert!(types.contains(
            "--   variant        -> { tag = \"<case-name>\", value = <payload or nil> }"
        ));
        assert!(types.contains(
            "--   result<ok,err> -> { tag = \"ok\" | \"err\", value = <payload or nil> }"
        ));
        assert!(types.contains("--   flags          -> integer bitmask"));
        assert!(types.contains("--   char           -> integer Unicode codepoint"));
        assert!(types.contains("---@alias Perms integer"));
        assert!(types.contains(
            "`Perms` is an integer bitmask; flags: `read` = bit 0, `write` = bit 1, `exec` = bit 2."
        ));
        assert!(types.contains("---@class Point"));
        assert!(types.contains("---@field tags string[]"));
        assert!(types.contains("---@field opt integer|nil"));
        assert!(types.contains("---@field kind Kind"));
        assert!(types.contains("---@class Shape"));
        assert!(types.contains(
            "--- Tagged variant table: `{ tag = \"<case-name>\", value = <payload or nil> }`."
        ));
        assert!(types.contains(
            "---@field tag string One of: \"none\" | \"point\" | \"text\" | \"config\"."
        ));
        assert!(
            types.contains("---@field value? any Payload for the tagged case; nil for unit cases.")
        );
        assert!(types.contains("--- Takes a config."));
        assert!(types.contains("---@param xs integer[]"));
        assert!(types.contains("---@return string[]"));
        assert!(types.contains("---@param x integer|nil"));
        assert!(types.contains("---@return string|nil"));
        assert!(types.contains("---@param p table<integer, integer|string|Point>"));
        assert!(types.contains("---@return table<integer, integer|Point>"));
        assert!(types.contains("---@param v Shape"));
        assert!(types.contains("---@return Shape"));
        assert!(types.contains("---@param f integer"));
        assert!(types.contains("---@return integer"));
        assert!(types.contains("---@param c integer"));
        assert!(types.contains("---@param xs integer[][]"));
        assert!(types.contains("---@return (string|nil)[]"));
        assert!(types.contains("---@param p Point[]"));
        assert!(types.contains("---@return Point[]"));
        assert!(types.contains("---@param m Shape|nil"));
        assert!(types.contains("---@return Shape|nil"));
        assert!(
            types.contains("depth-first field order (name, tags, point.x, point.y, opt, kind)")
        );
        assert!(types.contains("function Bot.take_config_flat(c) end"));
    }

    #[test]
    fn sets_vector_metatable_and_inherits_vector_types() {
        let mut resolve = Resolve::default();
        let package = resolve
            .push_str(
                "vector.wit",
                r#"
                    package example:bot;

                    interface io {
                        record position {
                            x: f64,
                            y: f64,
                        }

                        record vector {
                            x: f64,
                            y: f64,
                        }

                        record config {
                            mount: vector,
                            size: vector,
                            label: string,
                        }

                        get-position: func() -> position;
                        get-config: func() -> config;
                    }

                    world bot {
                        import io;
                    }
                "#,
            )
            .unwrap();

        let generated = generate_from_resolve(&resolve, package, "bot").unwrap();
        let bridge = &generated.rust_bridge;
        let types = &generated.lua_types;

        let metatable_lookup =
            "lua_getfield(L, LUA_REGISTRYINDEX, c\"luamagnetar.vector_metatable\".as_ptr());";
        assert!(bridge.contains(metatable_lookup));
        assert!(bridge.contains("lua_setmetatable(L, -2);"));
        assert!(bridge.contains("lua_pop(L, 1);"));

        let position_start = bridge.find("fn l_Bot_get_position(").unwrap();
        let position_end = bridge.find("fn l_Bot_get_position_flat(").unwrap();
        let position_body = &bridge[position_start..position_end];
        assert_eq!(
            position_body.matches("lua_setmetatable(L, -2);").count(),
            1
        );

        let config_start = bridge.find("fn l_Bot_get_config(").unwrap();
        let config_end = bridge.find("fn l_Bot_get_config_flat(").unwrap();
        let config_body = &bridge[config_start..config_end];
        assert_eq!(config_body.matches(metatable_lookup).count(), 2);
        assert_eq!(config_body.matches("lua_setmetatable(L, -2);").count(), 2);

        let config_flat_start = bridge.find("fn l_Bot_get_config_flat(").unwrap();
        let config_flat_tail = &bridge[config_flat_start..];
        let config_flat_end = config_flat_tail.find("\n}\n").unwrap();
        let config_flat_body = &config_flat_tail[..config_flat_end];
        assert!(!config_flat_body.contains("lua_setmetatable"));

        assert!(types.contains("---@class Vector\n"));
        assert!(types.contains("---@class Position : Vector\n"));
        assert!(types.contains("---@class Config\n"));
        assert!(types.contains("---@param metatable table|nil"));
        assert!(types.contains("function Bot.set_vector_metatable(metatable) end"));
    }

    #[test]
    fn rejects_unsupported_wit_types() {
        let mut resolve = Resolve::default();
        let package = resolve
            .push_str(
                "future.wit",
                r#"
                    package example:bot;
                    interface io {
                        take: func(value: future<u32>);
                    }
                    world bot { import io; }
                "#,
            )
            .unwrap();
        let err = generate_from_resolve(&resolve, package, "bot").unwrap_err();
        assert!(err.contains("future"), "unexpected error: {err}");

        let mut resolve = Resolve::default();
        let package = resolve
            .push_str(
                "resource.wit",
                r#"
                    package example:bot;
                    interface io {
                        resource thing;
                        take: func(value: own<thing>);
                    }
                    world bot { import io; }
                "#,
            )
            .unwrap();
        let err = generate_from_resolve(&resolve, package, "bot").unwrap_err();
        assert!(
            err.contains("resource") || err.contains("handle"),
            "unexpected error: {err}"
        );
    }
}
