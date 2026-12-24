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

const LUA_ENTRYPOINT_DOCS: &str = r#"--- Per-frame bot callback invoked once every simulation tick (100 Hz).
--- If a global `run()` function is also defined, `run()` takes priority and `tick()` will not be called.
function tick() end

--- `run()` is wrapped into a Lua coroutine that's resumed every tick.
--- This allows an infinite loop that calls either `coroutine.yield()` or `Bot.sleep()`
--- If `run()` returns, it restarts on the following tick, acting like `tick()`.
function run() end
"#;

/// Generated outputs for a WIT world.
pub struct Generated {
    /// Rust bridge included by `luamagnetar-runtime`.
    pub rust_bridge: String,
    /// LuaLS type definitions embedded by the `luamagnetar` CLI.
    pub lua_types: String,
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

        let mut args = Vec::new();
        for (index, param) in function.params.iter().enumerate() {
            let arg = format!("a{}", index + 1);
            self.emit_param_conversion(out, &arg, index + 1, param.ty, info)?;
            args.push(arg);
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
                self.emit_push_value(out, "r", result, 8, info, &key_indices)?;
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

        let mut args = Vec::new();
        for (index, param) in function.params.iter().enumerate() {
            let arg = format!("a{}", index + 1);
            self.emit_param_conversion(out, &arg, index + 1, param.ty, info)?;
            args.push(arg);
        }

        let call = format!("{}::{name}({})", info.rust_module, args.join(", "));
        let result = function
            .result
            .ok_or_else(|| format!("flat binding requires a return type for `{name}`"))?;
        writeln!(out, "        let r = {call};").unwrap();
        let field_keys = HashMap::new();
        let count = self.emit_push_flat_value(out, "r", result, 8, info, &field_keys)?;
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
    ) -> Result<usize, String> {
        match ty {
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => {
                        self.emit_push_flat_value(out, expr, *inner, indent, info, field_keys)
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
                            )?;
                        }
                        Ok(count)
                    }
                    _ => {
                        self.emit_push_value(out, expr, ty, indent, info, field_keys)?;
                        Ok(1)
                    }
                }
            }
            _ => {
                self.emit_push_value(out, expr, ty, indent, info, field_keys)?;
                Ok(1)
            }
        }
    }

    fn emit_param_conversion(
        &self,
        out: &mut String,
        arg: &str,
        lua_index: usize,
        ty: Type,
        info: &InterfaceInfo<'_>,
    ) -> Result<(), String> {
        let pad = "        ";
        match ty {
            Type::String => {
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
            Type::Bool => {
                writeln!(out, "{pad}let {arg} = lua_toboolean(L, {lua_index}) != 0;").unwrap();
            }
            Type::F32 | Type::F64 => {
                let rust_ty = rust_primitive(ty).unwrap();
                writeln!(
                    out,
                    "{pad}let {arg} = luaL_checknumber(L, {lua_index}) as {rust_ty};"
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
                    "{pad}let {arg} = luaL_checkinteger(L, {lua_index}) as {rust_ty};"
                )
                .unwrap();
            }
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => {
                        self.emit_param_conversion(out, arg, lua_index, *inner, info)?;
                    }
                    TypeDefKind::Enum(enum_) => {
                        let path = self.type_rust_path(&info.rust_module, id)?;
                        let type_name = typedef
                            .name
                            .as_deref()
                            .ok_or_else(|| "anonymous enum in WIT interface".to_string())?
                            .to_upper_camel_case();
                        writeln!(
                            out,
                            "{pad}let {arg}: {path} = match luaL_checkinteger(L, {lua_index}) {{"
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
                    other => {
                        return Err(format!(
                            "cannot convert WIT type `{}` from Lua parameter",
                            other.as_str()
                        ));
                    }
                }
            }
            other => {
                return Err(format!(
                    "unsupported WIT parameter type `{other:?}` for `{}`",
                    info.global_name
                ));
            }
        }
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
            Type::String => {
                writeln!(
                    out,
                    "{pad}lua_pushlstring(L, {expr}.as_ptr() as *const c_char, {expr}.len());"
                )
                .unwrap();
            }
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => {
                        self.emit_push_value(out, expr, *inner, indent, info, field_keys)?;
                    }
                    TypeDefKind::Enum(_) => {
                        writeln!(out, "{pad}lua_pushinteger(L, {expr} as i64);").unwrap();
                    }
                    TypeDefKind::Record(record) => {
                        writeln!(out, "{pad}lua_createtable(L, 0, {});", record.fields.len())
                            .unwrap();
                        let field_indent = indent + 4;
                        let field_pad = " ".repeat(field_indent);
                        for field in &record.fields {
                            let field_name = field.name.to_snake_case();
                            let key_index = field_keys.get(&field_name).ok_or_else(|| {
                                format!("missing cached field key for `{field_name}`")
                            })?;
                            writeln!(
                                out,
                                "{field_pad}lua_pushvalue(L, lua_upvalueindex({key_index}));"
                            )
                            .unwrap();
                            let field_expr = format!("{expr}.{field_name}");
                            self.emit_push_value(
                                out,
                                &field_expr,
                                field.ty,
                                field_indent,
                                info,
                                field_keys,
                            )?;
                            writeln!(out, "{field_pad}lua_rawset(L, -3);").unwrap();
                        }
                    }
                    other => {
                        return Err(format!(
                            "cannot convert WIT type `{}` to Lua return value",
                            other.as_str()
                        ));
                    }
                }
            }
            other => {
                return Err(format!(
                    "unsupported WIT return type `{other:?}` for `{}`",
                    info.global_name
                ));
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
                    TypeDefKind::Type(inner) => {
                        self.collect_record_leaf_paths(*inner, prefix, out)
                    }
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
        let mut out =
            String::from("---@meta\n-- Auto-generated by luamagnetar-wit-lua. Do not edit.\n\n");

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
                let TypeDefKind::Record(record) = &typedef.kind else {
                    continue;
                };
                emit_docs(&mut out, &typedef.docs, "");
                let type_name = name.to_upper_camel_case();
                writeln!(out, "---@class {type_name}").unwrap();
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
                    let paths: Vec<&str> =
                        leaves.iter().map(|(path, _)| path.as_str()).collect();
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
            | Type::S64 => "integer".to_string(),
            Type::F32 | Type::F64 => "number".to_string(),
            Type::String => "string".to_string(),
            Type::Id(id) => {
                let typedef = &self.resolve.types[id];
                match &typedef.kind {
                    TypeDefKind::Type(inner) => self.lua_type(*inner)?,
                    TypeDefKind::Enum(_) | TypeDefKind::Record(_) => typedef
                        .name
                        .as_deref()
                        .ok_or_else(|| "anonymous named type in WIT interface".to_string())?
                        .to_upper_camel_case(),
                    other => {
                        return Err(format!(
                            "unsupported WIT type `{}` in Lua type mapping",
                            other.as_str()
                        ));
                    }
                }
            }
            other => {
                return Err(format!(
                    "unsupported WIT type `{other:?}` in Lua type mapping"
                ));
            }
        })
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
        assert!(
            generated
                .rust_bridge
                .contains("fn l_Bot_get_position_flat")
        );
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
        assert!(
            !generated
                .rust_bridge
                .contains("fn l_Bot_set_thrust_flat")
        );
        assert!(
            !generated
                .rust_bridge
                .contains("fn l_Bot_get_type_flat")
        );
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
        assert!(
            bridge.contains("lua_setfield(L, -2, c\"get_wrapper_flat\".as_ptr());")
        );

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
        assert_eq!(register.matches("lua_pushstring(L, c\"x\".as_ptr());").count(), 1);
        let wrapper_closure = register
            .find("lua_pushcclosure(L, l_Bot_get_wrapper, 12);")
            .unwrap();
        assert!(wrapper_closure > key_cursor);
        assert!(
            register
                .contains("lua_pushcclosure(L, l_Bot_get_wrapper_flat, 0);")
        );
        assert!(
            register
                .contains("lua_pushcclosure(L, l_Bot_get_kind, 0);")
        );
        assert!(
            register
                .contains("lua_pushcclosure(L, l_Bot_set_only, 0);")
        );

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

        assert!(generated.lua_types.contains("function Bot.get_wrapper_flat(flag) end"));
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
}
