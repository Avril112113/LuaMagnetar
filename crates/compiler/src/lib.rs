#![allow(non_snake_case, non_camel_case_types)]

use core::ffi::{c_char, c_int, c_void};
use core::ptr;
use mlua_sys::*;

wit_bindgen::generate!({
	path: "wit/compiler.wit",
	world: "compiler",
});

unsafe extern "C-unwind" fn vec_writer(_L: *mut lua_State, p: *const c_void, sz: usize, ud: *mut c_void) -> c_int {
	unsafe {
		let out = &mut *(ud as *mut Vec<u8>);
		let slice = core::slice::from_raw_parts(p as *const u8, sz);
		out.extend_from_slice(slice);
		0
	}
}

struct Compiler;

impl Guest for Compiler {
	fn compile(source: String, chunk_name: String, strip: bool) -> Result<Vec<u8>, String> {
		unsafe {
			let l = luaL_newstate();
			if l.is_null() {
				return Err("Failed to allocate Lua state".into());
			}

			let mut cname = chunk_name;
			cname.push('\0');

			if luaL_loadbuffer(
				l,
				source.as_ptr() as *const c_char,
				source.len(),
				cname.as_ptr() as *const c_char,
			) != LUA_OK
			{
				let err_ptr = lua_tostring(l, -1);
				let msg = if !err_ptr.is_null() {
					core::ffi::CStr::from_ptr(err_ptr).to_string_lossy().into_owned()
				} else {
					"Unknown Lua syntax error".into()
				};
				lua_close(l);
				return Err(msg);
			}

			let mut bytecode = Vec::new();
			let rc = lua_dump(l, vec_writer, &mut bytecode as *mut Vec<u8> as *mut c_void, strip as c_int);
			lua_close(l);

			if rc != 0 {
				return Err(format!("lua_dump failed with code {rc}"));
			}

			Ok(bytecode)
		}
	}
}

export!(Compiler);

// Minimal libc shims so liblua.a links cleanly
#[unsafe(no_mangle)] pub unsafe extern "C" fn fopen(_: *const c_char, _: *const c_char) -> *mut c_void { ptr::null_mut() }
#[unsafe(no_mangle)] pub unsafe extern "C" fn freopen(_: *const c_char, _: *const c_char, _: *mut c_void) -> *mut c_void { ptr::null_mut() }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fclose(_: *mut c_void) -> c_int { 0 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fread(_: *mut c_void, _: usize, _: usize, _: *mut c_void) -> usize { 0 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn getc(_: *mut c_void) -> c_int { -1 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fgetc(_: *mut c_void) -> c_int { -1 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn fgets(_: *mut c_char, _: c_int, _: *mut c_void) -> *mut c_char { ptr::null_mut() }
#[unsafe(no_mangle)] pub unsafe extern "C" fn ungetc(_: c_int, _: *mut c_void) -> c_int { -1 }
#[unsafe(no_mangle)] pub unsafe extern "C" fn getenv(_: *const c_char) -> *mut c_char { ptr::null_mut() }
