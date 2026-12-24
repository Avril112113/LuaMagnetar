#!/usr/bin/env python3
import argparse
import re
from pathlib import Path

WIT_TO_RUST = {
	"u8": "u8", "u16": "u16", "u32": "u32", "u64": "u64",
	"s8": "i8", "s16": "i16", "s32": "i32", "s64": "i64",
	"f32": "f32", "f64": "f64", "bool": "bool",
}
WIT_TO_LUA = {
	"u8": "integer", "u16": "integer", "u32": "integer", "u64": "integer",
	"s8": "integer", "s16": "integer", "s32": "integer", "s64": "integer",
	"f32": "number", "f64": "number", "bool": "boolean", "string": "string",
}

def pascal_case(kebab: str) -> str:
	return "".join(p.capitalize() for p in kebab.split("-"))

def format_doc(doc: list, indent: str = "") -> list:
	return [f"{indent}---{line}" if line else f"{indent}---" for line in doc]

def doc_summary(doc: list) -> str:
	return " ".join(line.strip() for line in doc if line.strip())

def tokenize_wit(wit_text: str) -> list:
	tokens = []
	pending_docs = []
	i, n = 0, len(wit_text)

	while i < n:
		c = wit_text[i]
		if c.isspace():
			i += 1
			continue
		if wit_text.startswith("///", i):
			end = wit_text.find("\n", i)
			if end == -1:
				end = n
			pending_docs.append(wit_text[i + 3 : end].rstrip())
			i = end + 1
			continue
		if wit_text.startswith("/**", i) and not wit_text.startswith("/**/", i):
			end = wit_text.find("*/", i + 3)
			if end == -1:
				end = n
			for line in wit_text[i + 3 : end].splitlines():
				line = line.strip()
				if line.startswith("*"):
					line = line[1:]
					if line.startswith(" "):
						line = line[1:]
				pending_docs.append(line)
			i = end + 2
			continue
		if wit_text.startswith("//", i):
			end = wit_text.find("\n", i)
			i = n if end == -1 else end + 1
			continue
		if wit_text.startswith("/*", i):
			depth, j = 1, i + 2
			while j < n and depth:
				if wit_text.startswith("/*", j):
					depth += 1
					j += 2
				elif wit_text.startswith("*/", j):
					depth -= 1
					j += 2
				else:
					j += 1
			i = j
			continue
		if c == '"':
			j = i + 1
			while j < n:
				if wit_text[j] == "\\":
					j += 2
				elif wit_text[j] == '"':
					j += 1
					break
				else:
					j += 1
			tokens.append((wit_text[i:j], pending_docs))
			pending_docs = []
			i = j
			continue
		if wit_text.startswith("->", i):
			tokens.append(("->", pending_docs))
			pending_docs = []
			i += 2
			continue
		if c in "{}():;,<>=":
			tokens.append((c, pending_docs))
			pending_docs = []
			i += 1
			continue
		j = i
		while j < n:
			if wit_text[j].isspace() or wit_text[j] in '{}():;,<>="':
				break
			if wit_text.startswith("//", j) or wit_text.startswith("/*", j):
				break
			j += 1
		tokens.append((wit_text[i:j], pending_docs))
		pending_docs = []
		i = j
	return tokens

def find_matching(tokens: list, open_idx: int) -> int:
	depth = 0
	for idx in range(open_idx, len(tokens)):
		if tokens[idx][0] == "{":
			depth += 1
		elif tokens[idx][0] == "}":
			depth -= 1
			if depth == 0:
				return idx
	return len(tokens) - 1

def collect_type(tokens: list, idx: int, limit: int, stop: tuple) -> tuple:
	parts = []
	depth = 0
	while idx < limit:
		v = tokens[idx][0]
		if v in "<(":
			depth += 1
		elif v in ">)":
			if depth == 0:
				break
			depth -= 1
		if depth == 0 and v in stop:
			break
		parts.append(v)
		idx += 1
	return "".join(parts), idx

def parse_wit(wit_text: str) -> list:
	clean = "\n".join(line.split("//", 1)[0] for line in wit_text.splitlines())
	pkg_m = re.search(r"package\s+([a-zA-Z0-9_:-]+)\s*;", clean)
	pkg = pkg_m.group(1) if pkg_m else "magnetar:bot"
	tokens = tokenize_wit(wit_text)
	interfaces = []

	i = 0
	while i < len(tokens):
		if tokens[i][0] != "interface" or i + 1 >= len(tokens):
			i += 1
			continue
		name = tokens[i + 1][0]
		iface_docs = tokens[i][1] + tokens[i + 1][1]
		open_i = i + 2
		while open_i < len(tokens) and tokens[open_i][0] != "{":
			open_i += 1
		if open_i >= len(tokens):
			break
		close_i = find_matching(tokens, open_i)

		enums = {}
		enum_docs = {}
		enum_variant_docs = {}
		records = {}
		record_docs = {}
		field_docs = {}
		funcs = []
		func_docs = {}
		param_docs = {}

		k = open_i + 1
		while k < close_i:
			val, docs = tokens[k]

			if val == "enum" and k + 1 < close_i:
				ename = tokens[k + 1][0]
				enum_docs[ename] = docs + tokens[k + 1][1]
				ob = k + 2
				while ob < close_i and tokens[ob][0] != "{":
					ob += 1
				cb = find_matching(tokens, ob)
				variants = []
				vdocs = {}
				p = ob + 1
				while p < cb:
					if tokens[p][0] == ",":
						p += 1
						continue
					variant, vdoc = tokens[p]
					variants.append(variant)
					vdocs[variant] = vdoc
					p += 1
				enums[ename] = variants
				enum_variant_docs[ename] = vdocs
				k = cb + 1
				continue

			if val == "record" and k + 1 < close_i:
				rname = tokens[k + 1][0]
				record_docs[rname] = docs + tokens[k + 1][1]
				ob = k + 2
				while ob < close_i and tokens[ob][0] != "{":
					ob += 1
				cb = find_matching(tokens, ob)
				fields = []
				fdocs = {}
				p = ob + 1
				while p < cb:
					if tokens[p][0] == ",":
						p += 1
						continue
					fname, fdoc = tokens[p]
					fdocs[fname] = fdoc
					p += 1
					if p < cb and tokens[p][0] == ":":
						p += 1
					ftype, p = collect_type(tokens, p, cb, (",",))
					fields.append((fname, ftype))
					if p < cb and tokens[p][0] == ",":
						p += 1
				records[rname] = fields
				field_docs[rname] = fdocs
				k = cb + 1
				continue

			if (
				k + 3 < close_i
				and tokens[k + 1][0] == ":"
				and tokens[k + 2][0] == "func"
				and tokens[k + 3][0] == "("
			):
				fname = val
				func_docs[fname] = docs
				p = k + 4
				params = []
				pdocs = {}
				while p < close_i and tokens[p][0] != ")":
					if tokens[p][0] == ",":
						p += 1
						continue
					pname, pdoc = tokens[p]
					pdocs[pname] = pdoc
					p += 1
					if p < close_i and tokens[p][0] == ":":
						p += 1
					ptype, p = collect_type(tokens, p, close_i, (",", ")"))
					params.append((pname, ptype))
					if p < close_i and tokens[p][0] == ",":
						p += 1
				ret = None
				if p + 1 < close_i and tokens[p + 1][0] == "->":
					ret, p = collect_type(tokens, p + 2, close_i, (";",))
				while p < close_i and tokens[p][0] != ";":
					p += 1
				funcs.append((fname, params, ret))
				param_docs[fname] = pdocs
				k = p + 1
				continue

			k += 1

		interfaces.append({
			"pkg": pkg,
			"name": name,
			"doc": iface_docs,
			"enums": enums,
			"enum_docs": enum_docs,
			"enum_variant_docs": enum_variant_docs,
			"records": records,
			"record_docs": record_docs,
			"field_docs": field_docs,
			"funcs": funcs,
			"func_docs": func_docs,
			"param_docs": param_docs,
		})
		i = close_i + 1
	return interfaces

def generate_rust(interfaces: list) -> str:
	out = ["// Auto-generated by gen_wit_lua.py", ""]
	for iface in interfaces:
		irs = iface["name"].replace("-", "_")
		gname = "Bot" if iface["name"] == "io" else irs
		mod = f"crate::{iface['pkg'].replace(':', '::').replace('-', '_')}::{irs}"

		for fname, params, ret in iface["funcs"]:
			frs = fname.replace("-", "_")
			out.append(f"unsafe extern \"C-unwind\" fn l_{gname}_{frs}(L: *mut lua_State) -> c_int {{")
			args = []
			for i, (_, pt) in enumerate(params, 1):
				v = f"a{i}"
				if pt == "string":
					out.append(f"\tlet mut {v}_l = 0usize; let {v}_p = unsafe {{ luaL_checklstring(L, {i}, &mut {v}_l) }};")
					out.append(f"\tlet {v} = unsafe {{ core::str::from_utf8_unchecked(core::slice::from_raw_parts({v}_p as *const u8, {v}_l)) }};")
				elif pt in ("f32", "f64"):
					out.append(f"\tlet {v} = unsafe {{ luaL_checknumber(L, {i}) as {WIT_TO_RUST[pt]} }};")
				elif pt == "bool":
					out.append(f"\tlet {v} = unsafe {{ lua_toboolean(L, {i}) != 0 }};")
				elif pt in iface["enums"]:
					out.append(f"\tlet {v}: {mod}::{pascal_case(pt)} = unsafe {{ core::mem::transmute(luaL_checkinteger(L, {i}) as u8) }};")
				else:
					out.append(f"\tlet {v} = unsafe {{ luaL_checkinteger(L, {i}) as {WIT_TO_RUST[pt]} }};")
				args.append(v)

			call = f"{mod}::{frs}({', '.join(args)})"
			if not ret:
				out.extend([f"\t{call};", "\t0"])
			elif ret in iface["records"]:
				fields = iface["records"][ret]
				out.extend([f"\tlet r = {call};", f"\tunsafe {{ lua_createtable(L, 0, {len(fields)}); }}"])
				for fn, ft in fields:
					fr = fn.replace("-", "_")
					if ft in iface["records"]:
						sfields = iface["records"][ft]
						out.append(f"\tunsafe {{ lua_createtable(L, 0, {len(sfields)}); }}")
						for sfn, _ in sfields:
							sfr = sfn.replace("-", "_")
							out.append(f"\tunsafe {{ lua_pushnumber(L, r.{fr}.{sfr} as f64); lua_setfield(L, -2, c\"{sfr}\".as_ptr()); }}")
						out.append(f"\tunsafe {{ lua_setfield(L, -2, c\"{fr}\".as_ptr()); }}")
					elif ft in ("f32", "f64"):
						out.append(f"\tunsafe {{ lua_pushnumber(L, r.{fr} as f64); lua_setfield(L, -2, c\"{fr}\".as_ptr()); }}")
					elif ft == "bool":
						out.append(f"\tunsafe {{ lua_pushboolean(L, r.{fr} as c_int); lua_setfield(L, -2, c\"{fr}\".as_ptr()); }}")
					else:
						out.append(f"\tunsafe {{ lua_pushinteger(L, r.{fr} as i64); lua_setfield(L, -2, c\"{fr}\".as_ptr()); }}")
				out.append("\t1")
			elif ret in ("f32", "f64"):
				out.extend([f"\tunsafe {{ lua_pushnumber(L, {call} as f64); }}", "\t1"])
			elif ret == "bool":
				out.extend([f"\tunsafe {{ lua_pushboolean(L, {call} as c_int); }}", "\t1"])
			else:
				out.extend([f"\tunsafe {{ lua_pushinteger(L, {call} as i64); }}", "\t1"])
			out.append("}\n")

		out.append(f"pub unsafe fn register_{gname}(L: *mut lua_State) {{")
		out.append(f"\tunsafe {{ lua_createtable(L, 0, {len(iface['funcs']) + len(iface['enums'])}); }}")
		for fname, _, _ in iface["funcs"]:
			frs = fname.replace("-", "_")
			out.append(f"\tunsafe {{ lua_pushcclosure(L, l_{gname}_{frs}, 0); lua_setfield(L, -2, c\"{frs}\".as_ptr()); }}")
		for ename, variants in iface["enums"].items():
			out.append(f"\tunsafe {{ lua_createtable(L, 0, {len(variants)}); }}")
			for idx, v in enumerate(variants):
				out.append(f"\tunsafe {{ lua_pushinteger(L, {idx}); lua_setfield(L, -2, c\"{v.replace('-', '_').upper()}\".as_ptr()); }}")
			out.append(f"\tunsafe {{ lua_setfield(L, -2, c\"{pascal_case(ename)}\".as_ptr()); }}")
		out.append(f"\tunsafe {{ lua_setglobal(L, c\"{gname}\".as_ptr()); }}")
		out.append("}\n")
	return "\n".join(out)
def generate_lua_meta(interfaces: list) -> str:
	out = ["---@meta", "-- Auto-generated by gen_wit_lua.py", ""]
	for iface in interfaces:
		gname = "Bot" if iface["name"] == "io" else iface["name"].replace("-", "_")
		for ename, variants in iface["enums"].items():
			ep = pascal_case(ename)
			out.extend(format_doc(iface["enum_docs"].get(ename, [])))
			out.append(f"---@enum {ep}\nlocal {ep} = {{")
			for i, v in enumerate(variants):
				variant_doc = iface["enum_variant_docs"].get(ename, {}).get(v, [])
				out.extend(format_doc(variant_doc, "\t"))
				out.append(f"\t{v.replace('-', '_').upper()} = {i},")
			out.append("}\n")

		for rname, fields in iface["records"].items():
			out.extend(format_doc(iface["record_docs"].get(rname, [])))
			out.append(f"---@class {pascal_case(rname)}")
			field_docs = iface["field_docs"].get(rname, {})
			for fn, ft in fields:
				field_line = f"---@field {fn.replace('-', '_')} {WIT_TO_LUA.get(ft, pascal_case(ft))}"
				desc = doc_summary(field_docs.get(fn, []))
				if desc:
					field_line += f" {desc}"
				out.append(field_line)
			out.append("")

		out.extend(format_doc(iface["doc"]))
		out.append(f"---@class {gname}_api")
		out.extend(f"---@field {pascal_case(e)} {pascal_case(e)}" for e in iface["enums"])
		out.append(f"{gname} = {{}}\n")

		for fname, params, ret in iface["funcs"]:
			pnames = []
			out.extend(format_doc(iface["func_docs"].get(fname, [])))
			func_param_docs = iface["param_docs"].get(fname, {})
			for pn, pt in params:
				p_lua = pn.replace("-", "_")
				pnames.append(p_lua)
				param_line = f"---@param {p_lua} {WIT_TO_LUA.get(pt, pascal_case(pt))}"
				desc = doc_summary(func_param_docs.get(pn, []))
				if desc:
					param_line += f" {desc}"
				out.append(param_line)
			if ret:
				out.append(f"---@return {WIT_TO_LUA.get(ret, pascal_case(ret))}")
			out.append(f"function {gname}.{fname.replace('-', '_')}({', '.join(pnames)}) end\n")

	out.extend([
		"---Per-frame bot callback invoked once every simulation tick (100 Hz).",
		"---Use `tick()` for stateless or table-driven state machines where you return at the end of each tick.",
		"---If a global `run()` function is also defined, `run()` takes priority and `tick()` will not be called.",
		"function tick() end",
		"",
		"---Imperative coroutine bot entrypoint executed across simulation ticks.",
		"---Unlike `tick()`, which is called fresh every frame, `run()` starts inside a Lua coroutine and",
		"---preserves locals and call stack across ticks. Call either `coroutine.yield()` (lightweight Lua yield)",
		"---or `Bot.sleep()` (host Wasm stack suspension) inside a loop to submit outputs and resume next tick.",
		"---If `run()` returns, it restarts on the following tick.",
		"function run() end",
		"",
	])
	return "\n".join(out)

def main() -> None:
	p = argparse.ArgumentParser()
	p.add_argument("--wit", required=True, type=Path)
	p.add_argument("--world", default="bot")
	p.add_argument("--rust-out", type=Path)
	p.add_argument("--lua-out", type=Path)
	args = p.parse_args()

	ifaces = parse_wit(args.wit.read_text(encoding="utf-8"))
	if args.rust_out:
		args.rust_out.parent.mkdir(parents=True, exist_ok=True)
		args.rust_out.write_text(generate_rust(ifaces), encoding="utf-8", newline="\n")
	if args.lua_out:
		args.lua_out.parent.mkdir(parents=True, exist_ok=True)
		args.lua_out.write_text(generate_lua_meta(ifaces), encoding="utf-8", newline="\n")

if __name__ == "__main__":
	main()
