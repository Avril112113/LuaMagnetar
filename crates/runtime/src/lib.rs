#![allow(non_snake_case, non_camel_case_types, unused_unsafe, unused_variables)]

mod libc_shims;

use core::ffi::{c_char, c_int};
use mlua_sys::*;
use luamagnetar_shared::{BUNDLE_CAPACITY, BUNDLE_MAGIC};

wit_bindgen::generate!({
	path: "../../../magnetar-cli/bot.wit",
	world: "bot",
});

use magnetar::bot::io;

include!(concat!(env!("OUT_DIR"), "/wit_lua_bridge.rs"));

#[repr(C, align(16))]
struct BundleStorage {
	magic: [u8; 16],
	payload_len: u32,
	data: [u8; BUNDLE_CAPACITY],
}

#[used]
static mut LUA_BUNDLE: BundleStorage = BundleStorage {
	magic: *BUNDLE_MAGIC,
	payload_len: 0,
	data: [0u8; BUNDLE_CAPACITY],
};

unsafe fn bundle_slice() -> &'static [u8] {
	let len = unsafe { core::ptr::read_volatile(&raw const LUA_BUNDLE.payload_len) } as usize;
	if len == 0 || len > BUNDLE_CAPACITY {
		return &[];
	}
	unsafe { &(&raw const LUA_BUNDLE.data).as_ref().unwrap()[..len] }
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Option<usize> {
	let bytes: [u8; 4] = buf.get(*pos..*pos + 4)?.try_into().ok()?;
	*pos += 4;
	Some(u32::from_le_bytes(bytes) as usize)
}

unsafe fn register_bundled_modules(l: *mut lua_State) {
	let buf = unsafe { bundle_slice() };
	let mut pos = 0;
	let Some(raw_count) = read_u32(buf, &mut pos) else { return };
	let count = raw_count & 0x7FFF_FFFF;

	unsafe {
		lua_getglobal(l, c"package".as_ptr());

		lua_getfield(l, -1, c"preload".as_ptr());
		for _ in 0..count {
			let Some(nlen) = read_u32(buf, &mut pos) else { break };
			let Some(name_bytes) = buf.get(pos..pos + nlen) else { break };
			pos += nlen;

			let Some(clen) = read_u32(buf, &mut pos) else { break };
			pos += clen;

			let Some(dlen) = read_u32(buf, &mut pos) else { break };
			pos += dlen;

			let mut cname = Vec::with_capacity(nlen + 1);
			cname.extend_from_slice(name_bytes);
			cname.push(0);

			lua_pushcfunction(l, load_bundled);
			lua_setfield(l, -2, cname.as_ptr() as *const c_char);
		}
		lua_pop(l, 1);

		lua_pushstring(l, c"".as_ptr());
		lua_setfield(l, -2, c"path".as_ptr());

		lua_pushstring(l, c"".as_ptr());
		lua_setfield(l, -2, c"cpath".as_ptr());

		lua_getfield(l, -1, c"searchers".as_ptr());
		for i in 2..luaL_len(l, -1) {
			lua_pushnil(l);
			lua_seti(l, -2, i);
		}
		lua_pop(l, 1);

		lua_pop(l, 1);
	}
}

unsafe extern "C-unwind" fn load_bundled(L: *mut lua_State) -> c_int {
	unsafe {
		let mut req_len = 0usize;
		let name_ptr = lua_tolstring(L, 1, &mut req_len);
		if name_ptr.is_null() {
			return luaL_error(L, c"missing module name".as_ptr());
		}
		let req_name = core::slice::from_raw_parts(name_ptr as *const u8, req_len);

		let buf = bundle_slice();
		let mut pos = 0;
		let Some(raw_count) = read_u32(buf, &mut pos) else {
			return luaL_error(L, c"corrupt lua bundle".as_ptr());
		};
		let count = raw_count & 0x7FFF_FFFF;

		for _ in 0..count {
			let Some(nlen) = read_u32(buf, &mut pos) else { break };
			let Some(name_bytes) = buf.get(pos..pos + nlen) else { break };
			pos += nlen;

			let Some(clen) = read_u32(buf, &mut pos) else { break };
			let Some(chunk_bytes) = buf.get(pos..pos + clen) else { break };
			pos += clen;

			let Some(dlen) = read_u32(buf, &mut pos) else { break };
			let Some(code) = buf.get(pos..pos + dlen) else { break };
			pos += dlen;

			if name_bytes == req_name {
				if luaL_loadbuffer(
					L,
					code.as_ptr() as *const c_char,
					code.len(),
					chunk_bytes.as_ptr() as *const c_char,
				) != LUA_OK
				{
					return luaL_error(L, c"%s".as_ptr(), lua_tostring(L, -1));
				}
				lua_call(L, 0, 1);
				return 1;
			}
		}

		luaL_error(L, c"module not found".as_ptr())
	}
}

unsafe extern "C-unwind" fn lua_print(L: *mut lua_State) -> c_int {
	unsafe {
		let n = lua_gettop(L);
		if !io::debug_enabled() {
			return 0;
		}
		let mut line = String::new();
		for i in 1..=n {
			let mut len = 0usize;
			let ptr = luaL_tolstring(L, i, &mut len);
			if i > 1 {
				line.push('\t');
			}
			if !ptr.is_null() {
				line.push_str(&String::from_utf8_lossy(core::slice::from_raw_parts(ptr as *const u8, len)));
			}
			lua_pop(L, 1);
		}
		io::debug_text_relative(0.0, 3.5, &line, 60, 0xFFFFFF);
		0
	}
}

static mut LUA_STATE: *mut lua_State = core::ptr::null_mut();

unsafe fn get_or_init_lua() -> *mut lua_State {
	unsafe {
		if !LUA_STATE.is_null() {
			return LUA_STATE;
		}

		libc_shims::preserve_shims();

		let l = luaL_newstate();
		for (name, func) in [
			(c"_G", luaopen_base as lua_CFunction),
			(c"package", luaopen_package),
			(c"coroutine", luaopen_coroutine),
			(c"table", luaopen_table),
			(c"string", luaopen_string),
			(c"math", luaopen_math),
			(c"utf8", luaopen_utf8),
		] {
			luaL_requiref(l, name.as_ptr(), func, 1);
			lua_pop(l, 1);
		}

		lua_pushcfunction(l, lua_print);
		lua_setglobal(l, c"print".as_ptr());

		register_Bot(l);
		register_bundled_modules(l);

		lua_getglobal(l, c"require".as_ptr());
		lua_pushstring(l, c"main".as_ptr());
		if lua_pcall(l, 1, 0, 0) != LUA_OK {
			let err = lua_tostring(l, -1);
			if !err.is_null() && io::debug_enabled() {
				let msg = core::ffi::CStr::from_ptr(err).to_string_lossy();
				io::debug_text_relative(0.0, 4.5, &msg, 120, 0xFF4040);
			}
			lua_pop(l, 1);
		}

		LUA_STATE = l;
		l
	}
}

struct Bot;
static mut RUN_THREAD: *mut lua_State = core::ptr::null_mut();

impl Guest for Bot {
	fn tick() {
		unsafe {
			let l = get_or_init_lua();

			// 1. Imperative `run()` coroutine (supports both `coroutine.yield()` and `magnetar.sleep()`)
			lua_getglobal(l, c"run".as_ptr());
			let has_run = lua_isfunction(l, -1) != 0;
			lua_pop(l, 1);

			if has_run {
				if RUN_THREAD.is_null() {
					let co = lua_newthread(l);
					lua_setglobal(l, c"__magnetar_run_co".as_ptr()); // anchor in global so GC never collects it
					lua_getglobal(co, c"run".as_ptr());
					RUN_THREAD = co;
				}

				let mut nres: c_int = 0;
				let status = lua_resume(RUN_THREAD, l, 0, &mut nres);
				if nres > 0 {
					lua_pop(RUN_THREAD, nres);
				}

				if status == LUA_YIELD {
					lua_gc(l, LUA_GCSTEP, 2);
					return;
				} else if status == LUA_OK {
					RUN_THREAD = core::ptr::null_mut();
					lua_pushnil(l);
					lua_setglobal(l, c"__magnetar_run_co".as_ptr());
					lua_gc(l, LUA_GCSTEP, 2);
					return;
				} else {
					let err = lua_tostring(RUN_THREAD, -1);
					if !err.is_null() && io::debug_enabled() {
						let msg = core::ffi::CStr::from_ptr(err).to_string_lossy();
						io::debug_text_relative(0.0, 4.5, &msg, 120, 0xFF4040);
					}
					RUN_THREAD = core::ptr::null_mut();
					lua_pushnil(l);
					lua_setglobal(l, c"__magnetar_run_co".as_ptr());
					lua_gc(l, LUA_GCSTEP, 2);
					return;
				}
			}

			// 2. Per-frame `tick()` callback
			lua_getglobal(l, c"tick".as_ptr());
			if lua_isfunction(l, -1) != 0 {
				if lua_pcall(l, 0, 0, 0) != LUA_OK {
					let err = lua_tostring(l, -1);
					if !err.is_null() && io::debug_enabled() {
						let msg = core::ffi::CStr::from_ptr(err).to_string_lossy();
						io::debug_text_relative(0.0, 4.5, &msg, 120, 0xFF4040);
					}
					lua_pop(l, 1);
				}
			} else {
				lua_pop(l, 1);
			}

			lua_gc(l, LUA_GCSTEP, 2);
		}
	}
}

export!(Bot);
