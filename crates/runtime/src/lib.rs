#![allow(non_snake_case, non_camel_case_types, unused_unsafe, unused_variables)]

mod libc_shims;

use core::ffi::{c_char, c_int};
use core::sync::atomic::{AtomicBool, Ordering};
use mlua_sys::*;
use luamagnetar_shared::{BUNDLE_CAPACITY, BUNDLE_MAGIC};

wit_bindgen::generate!({
	path: "../../bot.wit",
	world: "bot",
});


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

const BUNDLE_STRIPPED_FLAG: u32 = 0x8000_0000;
const BUNDLE_MODULE_COUNT_MASK: u32 = !BUNDLE_STRIPPED_FLAG;
const BUNDLE_ENTRY_HEADER_LEN: usize = 12; // nlen, clen and dlen fields

unsafe fn bundle_slice() -> Option<&'static [u8]> {
	let len = unsafe { core::ptr::read_volatile(&raw const LUA_BUNDLE.payload_len) } as usize;
	if len == 0 {
		return Some(&[]);
	}
	if len > BUNDLE_CAPACITY {
		return None;
	}
	Some(unsafe { &(&raw const LUA_BUNDLE.data).as_ref().unwrap()[..len] })
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Option<u32> {
	let end = pos.checked_add(4)?;
	let bytes: [u8; 4] = buf.get(*pos..end)?.try_into().ok()?;
	*pos = end;
	Some(u32::from_le_bytes(bytes))
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
	let end = pos.checked_add(len)?;
	let bytes = buf.get(*pos..end)?;
	*pos = end;
	Some(bytes)
}

struct BundleEntry<'a> {
	name: &'a [u8],
	chunk_name: &'a [u8],
	code: &'a [u8],
}

fn parse_bundle_header(buf: &[u8]) -> Option<(usize, usize)> {
	let mut pos = 0;
	let raw_count = read_u32(buf, &mut pos)?;
	// The top bit is the stripped-debug-info flag; the rest is the module count.
	let count = (raw_count & BUNDLE_MODULE_COUNT_MASK) as usize;
	let remaining = buf.len().checked_sub(pos)?;
	if count > remaining / BUNDLE_ENTRY_HEADER_LEN {
		return None;
	}
	Some((pos, count))
}

fn parse_bundle_entry<'a>(buf: &'a [u8], pos: &mut usize) -> Option<BundleEntry<'a>> {
	let nlen = read_u32(buf, pos)? as usize;
	let name = read_bytes(buf, pos, nlen)?;
	if name.contains(&0) {
		return None;
	}

	let clen = read_u32(buf, pos)? as usize;
	let chunk_name = read_bytes(buf, pos, clen)?;
	// luaL_loadbufferx consumes the chunk name as a NUL-terminated C string.
	if chunk_name.last() != Some(&0) {
		return None;
	}

	let dlen = read_u32(buf, pos)? as usize;
	let code = read_bytes(buf, pos, dlen)?;

	Some(BundleEntry {
		name,
		chunk_name,
		code,
	})
}

fn validate_bundle(buf: &[u8]) -> Option<()> {
	let (mut pos, count) = parse_bundle_header(buf)?;
	for _ in 0..count {
		parse_bundle_entry(buf, &mut pos)?;
	}
	if pos == buf.len() {
		Some(())
	} else {
		None
	}
}

/// Registers module loaders for the embedded bundle. Returns `false` when the
/// bundle is malformed or truncated.
unsafe fn register_bundled_modules(l: *mut lua_State) -> bool {
	let Some(buf) = (unsafe { bundle_slice() }) else {
		return false;
	};
	if buf.is_empty() {
		return true;
	}
	if validate_bundle(buf).is_none() {
		return false;
	}
	let Some((mut pos, count)) = parse_bundle_header(buf) else {
		return false;
	};

	unsafe {
		lua_getglobal(l, c"package".as_ptr());

		lua_getfield(l, -1, c"preload".as_ptr());
		for _ in 0..count {
			let Some(entry) = parse_bundle_entry(buf, &mut pos) else {
				return false;
			};

			let Some(cap) = entry.name.len().checked_add(1) else {
				return false;
			};
			let mut cname = Vec::with_capacity(cap);
			cname.extend_from_slice(entry.name);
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
	true
}

unsafe extern "C-unwind" fn load_bundled(L: *mut lua_State) -> c_int {
	unsafe {
		let mut req_len = 0usize;
		let name_ptr = lua_tolstring(L, 1, &mut req_len);
		if name_ptr.is_null() {
			return luaL_error(L, c"missing module name".as_ptr());
		}
		let req_name = core::slice::from_raw_parts(name_ptr as *const u8, req_len);

		let Some(buf) = (unsafe { bundle_slice() }) else {
			return luaL_error(L, c"corrupt lua bundle".as_ptr());
		};
		if buf.is_empty() || validate_bundle(buf).is_none() {
			return luaL_error(L, c"corrupt lua bundle".as_ptr());
		}
		let Some((mut pos, count)) = parse_bundle_header(buf) else {
			return luaL_error(L, c"corrupt lua bundle".as_ptr());
		};

		for _ in 0..count {
			let Some(entry) = parse_bundle_entry(buf, &mut pos) else {
				return luaL_error(L, c"corrupt lua bundle".as_ptr());
			};

			if entry.name == req_name {
				if luaL_loadbufferx(
					L,
					entry.code.as_ptr() as *const c_char,
					entry.code.len(),
					entry.chunk_name.as_ptr() as *const c_char,
					c"b".as_ptr(),
				) != LUA_OK
				{
					let mut err_len = 0usize;
					let err = lua_tolstring(L, -1, &mut err_len);
					if err.is_null() {
						return luaL_error(L, c"failed to load bundled module".as_ptr());
					}
					return luaL_error(L, c"%s".as_ptr(), err);
				}
				lua_call(L, 0, 1);
				return 1;
			}
		}

		luaL_error(L, c"module not found".as_ptr())
	}
}

// unsafe extern "C-unwind" fn lua_print(L: *mut lua_State) -> c_int {
// 	unsafe {
// 		let n = lua_gettop(L);
// 		if !io::debug_enabled() {
// 			return 0;
// 		}
// 		let mut line = String::new();
// 		for i in 1..=n {
// 			let mut len = 0usize;
// 			let ptr = luaL_tolstring(L, i, &mut len);
// 			if i > 1 {
// 				line.push('\t');
// 			}
// 			if !ptr.is_null() {
// 				line.push_str(&String::from_utf8_lossy(core::slice::from_raw_parts(ptr as *const u8, len)));
// 			}
// 			lua_pop(L, 1);
// 		}
// 		println!("{}", line);
// 		0
// 	}
// }

static mut LUA_STATE: *mut lua_State = core::ptr::null_mut();
static STARTUP_COMPLETE: AtomicBool = AtomicBool::new(false);
static DEBUG_ENABLED: AtomicBool = AtomicBool::new(false);

// Lua 5.5's incremental GC parameters. Keep the per-step work quantum small
// (one sweep batch / a few marked objects) so GC fuel is spread across ticks,
// and temporarily raise stepmul if the Lua heap grows large enough that the
// collector needs more throughput to mark the live set and keep memory bounded.
const GC_STEP_SIZE: c_int = 1024;
const GC_STEPMUL_MIN: c_int = 7;
const GC_TUNE_INTERVAL_TICKS: u32 = 8;
static mut GC_STEPMUL: c_int = GC_STEPMUL_MIN;
static mut GC_TUNE_TICKS: u32 = 0;

fn gc_stepmul_for_heap_kib(kib: c_int) -> c_int {
	if kib < 400 {
		GC_STEPMUL_MIN
	} else if kib < 700 {
		12
	} else if kib < 1000 {
		20
	} else if kib < 1400 {
		35
	} else if kib < 2000 {
		60
	} else if kib < 3000 {
		100
	} else {
		200
	}
}

/// Re-evaluates the incremental GC step multiplier after allocations grow the
/// Lua heap. Sampling is periodic because the GC only needs to catch sustained
/// growth, and `lua_gc` is a call into the Lua runtime.
unsafe fn tune_gc(l: *mut lua_State) {
	unsafe {
		GC_TUNE_TICKS = GC_TUNE_TICKS.wrapping_add(1);
		if GC_TUNE_TICKS < GC_TUNE_INTERVAL_TICKS {
			return;
		}
		GC_TUNE_TICKS = 0;

		let kib = lua_gc(l, LUA_GCCOUNT, 0);
		if kib < 0 {
			return;
		}
		let target = gc_stepmul_for_heap_kib(kib);
		if target != GC_STEPMUL {
			GC_STEPMUL = target;
			lua_gc(l, LUA_GCPARAM, LUA_GCPSTEPMUL, target);
		}
	}
}

/// Guards the host `Bot.sleep` import during startup, where it would trap.
unsafe extern "C-unwind" fn l_Bot_sleep_guarded(L: *mut lua_State) -> c_int {
	unsafe {
		if !STARTUP_COMPLETE.load(Ordering::Acquire) {
			return luaL_error(L, c"cannot call Bot.sleep() during startup".as_ptr());
		}
		l_Bot_sleep(L)
	}
}

unsafe extern "C-unwind" fn l_Bot_debug_enabled_cached(L: *mut lua_State) -> c_int {
	unsafe {
		lua_pushboolean(L, DEBUG_ENABLED.load(Ordering::Relaxed) as c_int);
		1
	}
}

unsafe extern "C-unwind" fn l_Bot_debug_draw_gated(L: *mut lua_State) -> c_int {
	unsafe {
		if !DEBUG_ENABLED.load(Ordering::Relaxed) {
			return 0;
		}
		l_Bot_debug_draw(L)
	}
}

unsafe extern "C-unwind" fn l_Bot_debug_line_gated(L: *mut lua_State) -> c_int {
	unsafe {
		if !DEBUG_ENABLED.load(Ordering::Relaxed) {
			return 0;
		}
		l_Bot_debug_line(L)
	}
}

unsafe extern "C-unwind" fn l_Bot_debug_text_gated(L: *mut lua_State) -> c_int {
	unsafe {
		if !DEBUG_ENABLED.load(Ordering::Relaxed) {
			return 0;
		}
		l_Bot_debug_text(L)
	}
}

unsafe extern "C-unwind" fn l_Bot_debug_text_relative_gated(L: *mut lua_State) -> c_int {
	unsafe {
		if !DEBUG_ENABLED.load(Ordering::Relaxed) {
			return 0;
		}
		l_Bot_debug_text_relative(L)
	}
}

/// Forwards `print` to the original Lua implementation only when debugging is
/// enabled; Arena runs discard stdout anyway.
unsafe extern "C-unwind" fn l_print_gated(L: *mut lua_State) -> c_int {
	unsafe {
		if !DEBUG_ENABLED.load(Ordering::Relaxed) {
			return 0;
		}
		let nargs = lua_gettop(L);
		lua_pushvalue(L, lua_upvalueindex(1));
		lua_insert(L, 1);
		lua_call(L, nargs, 0);
		0
	}
}

/// Registry key shared with generated bindings: the user-provided metatable
/// applied to returned vector-like records.
const VECTOR_METATABLE_KEY: &core::ffi::CStr = c"luamagnetar.vector_metatable";

/// Sets the metatable applied to returned vector tables; nil clears it.
unsafe extern "C-unwind" fn l_Bot_set_vector_metatable(L: *mut lua_State) -> c_int {
	unsafe {
		if lua_isnoneornil(L, 1) != 0 {
			lua_pushnil(L);
		} else if lua_istable(L, 1) == 0 {
			return luaL_error(L, c"expected table or nil for vector metatable".as_ptr());
		} else {
			lua_pushvalue(L, 1);
		}
		lua_setfield(L, LUA_REGISTRYINDEX, VECTOR_METATABLE_KEY.as_ptr());
		0
	}
}

/// Replaces selected generated bindings and `print` with runtime wrappers.
unsafe fn install_runtime_overrides(l: *mut lua_State) {
	unsafe {
		lua_getglobal(l, c"Bot".as_ptr());

		lua_pushcfunction(l, l_Bot_sleep_guarded);
		lua_setfield(l, -2, c"sleep".as_ptr());

		lua_pushcfunction(l, l_Bot_debug_enabled_cached);
		lua_setfield(l, -2, c"debug_enabled".as_ptr());

		lua_pushcfunction(l, l_Bot_debug_draw_gated);
		lua_setfield(l, -2, c"debug_draw".as_ptr());

		lua_pushcfunction(l, l_Bot_debug_line_gated);
		lua_setfield(l, -2, c"debug_line".as_ptr());

		lua_pushcfunction(l, l_Bot_debug_text_gated);
		lua_setfield(l, -2, c"debug_text".as_ptr());

		lua_pushcfunction(l, l_Bot_debug_text_relative_gated);
		lua_setfield(l, -2, c"debug_text_relative".as_ptr());

		lua_pushcfunction(l, l_Bot_set_vector_metatable);
		lua_setfield(l, -2, c"set_vector_metatable".as_ptr());

		lua_pop(l, 1);

		lua_getglobal(l, c"print".as_ptr());
		lua_pushcclosure(l, l_print_gated, 1);
		lua_setglobal(l, c"print".as_ptr());
	}
}

/// Stops the Wasm instance with a trap; used for unrecoverable runtime errors.
fn trap() -> ! {
	#[cfg(target_arch = "wasm32")]
	unsafe {
		core::arch::wasm32::unreachable()
	}
	#[cfg(not(target_arch = "wasm32"))]
	{
		panic!("wasm trap requested")
	}
}

/// Protected-call error handler: returns the error message with a traceback.
unsafe extern "C-unwind" fn lua_error_handler(L: *mut lua_State) -> c_int {
	unsafe {
		let mut msg_len = 0usize;
		let msg = lua_tolstring(L, 1, &mut msg_len);
		if msg.is_null() {
			// Non-string error objects are described by type instead of passing
			// a null pointer to the formatter.
			let type_name = luaL_typename(L, 1);
			if type_name.is_null() {
				luaL_traceback(L, L, c"(error object is not a string)".as_ptr(), 1);
			} else {
				lua_pushfstring(L, c"(error object is a %s value)".as_ptr(), type_name);
				let fallback = lua_tostring(L, -1);
				if fallback.is_null() {
					luaL_traceback(L, L, c"(error object is not a string)".as_ptr(), 1);
				} else {
					luaL_traceback(L, L, fallback, 1);
				}
			}
		} else {
			luaL_traceback(L, L, msg, 1);
		}
		1
	}
}

unsafe fn push_traceback_handler(l: *mut lua_State) -> c_int {
	unsafe {
		lua_pushcfunction(l, lua_error_handler);
		lua_gettop(l)
	}
}

unsafe fn print_lua_error(l: *mut lua_State) {
	unsafe {
		let mut len = 0usize;
		let err = lua_tolstring(l, -1, &mut len);
		if err.is_null() {
			let type_name = luaL_typename(l, -1);
			if type_name.is_null() {
				eprintln!("(error object is not a string)");
			} else {
				let type_name = core::ffi::CStr::from_ptr(type_name).to_string_lossy();
				eprintln!("(error object is not a string, got {type_name})");
			}
		} else {
			let bytes = core::slice::from_raw_parts(err as *const u8, len);
			eprintln!("{}", String::from_utf8_lossy(bytes));
		}
	}
}

/// Prints an error object from `err_state` and a traceback generated from it,
/// without letting traceback generation hide the original error.
unsafe fn report_lua_error(l: *mut lua_State, err_state: *mut lua_State) {
	unsafe {
		print_lua_error(err_state);
		let top = lua_gettop(l);
		luaL_traceback(l, err_state, core::ptr::null(), 0);
		if lua_gettop(l) == top + 1 {
			print_lua_error(l);
			lua_pop(l, 1);
		}
	}
}

unsafe fn get_or_init_lua() -> *mut lua_State {
	unsafe {
		if !LUA_STATE.is_null() {
			return LUA_STATE;
		}

		libc_shims::preserve_shims();

		let l = luaL_newstate();
		if l.is_null() {
			eprintln!("Luamagnetar runtime: failed to allocate Lua state (out of memory)");
			trap();
		}

		// Use incremental mode (generational write barriers cost extra fuel on
		// table-heavy bots). A large 128 KB step caused single GC steps to
		// mark/sweep massive backlogs and created 2-3x fuel spikes inside a
		// tick; a 1 KB step with a low multiplier turns GC work into frequent
		// bounded steps while keeping average fuel similar. `tune_gc` raises
		// the multiplier only when the Lua heap grows enough to need it.
		GC_STEPMUL = GC_STEPMUL_MIN;
		GC_TUNE_TICKS = 0;
		lua_gc(l, LUA_GCPARAM, LUA_GCPSTEPSIZE, GC_STEP_SIZE);
		lua_gc(l, LUA_GCPARAM, LUA_GCPSTEPMUL, GC_STEPMUL_MIN);
		for (name, func) in [
			(c"_G", luaopen_base as lua_CFunction),
			(c"package", luaopen_package),
			(c"coroutine", luaopen_coroutine),
			(c"table", luaopen_table),
			(c"string", luaopen_string),
			(c"math", luaopen_math),
			(c"utf8", luaopen_utf8),
			(c"debug", luaopen_debug),
		] {
			luaL_requiref(l, name.as_ptr(), func, 1);
			lua_pop(l, 1);
		}

		// lua_pushcfunction(l, lua_print);
		// lua_setglobal(l, c"print".as_ptr());

		DEBUG_ENABLED.store(
			crate::magnetar::bot::io::debug_enabled(),
			Ordering::Release,
		);
		register_Bot(l);
		install_runtime_overrides(l);

		if !register_bundled_modules(l) {
			eprintln!("Luamagnetar runtime: corrupt or truncated Lua bundle");
			trap();
		}

		let errfunc = push_traceback_handler(l);
		lua_getglobal(l, c"require".as_ptr());
		lua_pushstring(l, c"main".as_ptr());
		if lua_pcall(l, 1, 0, errfunc) != LUA_OK {
			print_lua_error(l);
			lua_pop(l, 1);
			lua_remove(l, errfunc);
			trap();
		}
		lua_remove(l, errfunc);

		resolve_entry_point(l);
		GC_TUNE_TICKS = GC_TUNE_INTERVAL_TICKS - 1;
		tune_gc(l);

		STARTUP_COMPLETE.store(true, Ordering::Release);

		LUA_STATE = l;
		l
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryMode {
	None,
	Run,
	Tick,
}

static mut ENTRY_MODE: EntryMode = EntryMode::None;
static mut ENTRY_REF: c_int = LUA_NOREF;
static mut RUN_THREAD: *mut lua_State = core::ptr::null_mut();

/// Resolves `run` or `tick` once after `main` loads and caches its registry ref.
unsafe fn resolve_entry_point(l: *mut lua_State) {
	unsafe {
		lua_getglobal(l, c"run".as_ptr());
		if lua_isfunction(l, -1) != 0 {
			ENTRY_MODE = EntryMode::Run;
			ENTRY_REF = luaL_ref(l, LUA_REGISTRYINDEX);
			return;
		}
		lua_pop(l, 1);

		lua_getglobal(l, c"tick".as_ptr());
		if lua_isfunction(l, -1) != 0 {
			ENTRY_MODE = EntryMode::Tick;
			ENTRY_REF = luaL_ref(l, LUA_REGISTRYINDEX);
			return;
		}
		lua_pop(l, 1);

		ENTRY_MODE = EntryMode::None;
		ENTRY_REF = LUA_NOREF;
	}
}

/// Resumes the persistent `run()` coroutine (supports `coroutine.yield()` and `Bot.sleep()`).
unsafe fn run_tick(l: *mut lua_State) {
	unsafe {
		if RUN_THREAD.is_null() {
			let co = lua_newthread(l);
			if co.is_null() {
				eprintln!("Luamagnetar runtime: failed to create Lua thread (out of memory)");
				trap();
			}
			luaL_ref(l, LUA_REGISTRYINDEX); // anchor thread in registry so GC never collects it
			RUN_THREAD = co;
		}

		let co = RUN_THREAD;
		if lua_status(co) != LUA_YIELD {
			lua_rawgeti(co, LUA_REGISTRYINDEX, ENTRY_REF as lua_Integer);
		}

		let mut nres: c_int = 0;
		let status = lua_resume(co, l, 0, &mut nres);

		if status == LUA_YIELD {
			if nres > 0 {
				lua_pop(co, nres);
			}
		} else if status == LUA_OK {
			if nres > 0 {
				lua_pop(co, nres);
			}
			if lua_closethread(co, core::ptr::null_mut()) != LUA_OK {
				report_lua_error(l, co);
				trap();
			}
		} else {
			report_lua_error(l, co);
			trap();
		}
		tune_gc(l);
	}
}

unsafe fn tick_callback(l: *mut lua_State) {
	unsafe {
		let errfunc = push_traceback_handler(l);
		lua_rawgeti(l, LUA_REGISTRYINDEX, ENTRY_REF as lua_Integer);
		if lua_pcall(l, 0, 0, errfunc) != LUA_OK {
			print_lua_error(l);
			lua_pop(l, 1);
			lua_remove(l, errfunc);
			trap();
		}
		lua_remove(l, errfunc);
		tune_gc(l);
	}
}

struct Bot;

impl Guest for Bot {
	fn tick() {
		unsafe {
			let l = get_or_init_lua();
			match ENTRY_MODE {
				EntryMode::Run => run_tick(l),
				EntryMode::Tick => tick_callback(l),
				EntryMode::None => {}
			}
		}
	}
}

export!(Bot);
