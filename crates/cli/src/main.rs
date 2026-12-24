use clap::{Parser, Subcommand};
use luamagnetar_shared::{BUNDLE_CAPACITY, BUNDLE_MAGIC};
use notify::{Event, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use wasmtime::component::{Component, Linker, bindgen};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

const TEMPLATE_WASM: &[u8] =
    include_bytes!("../../runtime/target/wasm32-wasip3/release/luamagnetar_runtime.wasm");
const COMPILER_WASM: &[u8] =
    include_bytes!("../../compiler/target/wasm32-wasip3/release/luamagnetar_compiler.wasm");
const MAGNETAR_IO_LUA: &str = include_str!(concat!(env!("OUT_DIR"), "/magnetar_io.lua"));

bindgen!({
    path: "../compiler/wit/compiler.wit",
    world: "compiler",
    exports: { default: async },
});

const STARTER_MAIN_LUA: &str = r#"print("Magnetar Lua bot initialized!")

-- Local aliases are captured as upvalues by tick()/run(), avoiding global
-- lookups on the hot path. Precompute constants once at chunk load.
local Bot = Bot
local yield = coroutine.yield
local get_motion_flat = Bot.get_motion_flat
local scan_radar = Bot.scan_radar
local set_thrust = Bot.set_thrust
local debug_enabled = Bot.debug_enabled
local debug_text_relative = Bot.debug_text_relative
local SCAN_WIDTH = math.rad(30)

-- Option A: Per-frame callback (called once every tick, 100 Hz)
function tick()
	-- Flat accessor returns position.x, position.y, velocity.x, velocity.y,
	-- heading, angular_velocity in order without allocating nested tables.
	local x, y, vx, vy, heading, angular_velocity = get_motion_flat()
	scan_radar(0.0, SCAN_WIDTH)
	set_thrust(0, 25.0)

	if debug_enabled() then
		-- Format debug strings only when debugging is enabled.
		debug_text_relative(0.0, 2.5, string.format("hdg: %.2f", heading), 1, 0x71D6C8)
	end
end

-- Option B: Imperative coroutine loop (uncomment `run` and remove `tick` above)
-- Both `coroutine.yield()` (aliased as yield) and `Bot.sleep()` advance one tick.
--[[
function run()
	while true do
		local x, y, vx, vy, heading, angular_velocity = get_motion_flat()
		scan_radar(0.0, SCAN_WIDTH)
		set_thrust(0, 25.0)

		if debug_enabled() then
			debug_text_relative(0.0, 2.5, string.format("hdg: %.2f", heading), 1, 0x71D6C8)
		end

		yield() -- or Bot.sleep()
	end
end
]]
"#;

const VSCODE_SETTINGS_JSON: &str = r#"{
	"files.eol": "\n",
	"Lua.runtime.version": "Lua 5.5",
	"Lua.workspace.library": ["${workspaceFolder}/library"],
	"Lua.diagnostics.globals": ["tick", "run"],
	"Lua.workspace.checkThirdParty": false,
	"Lua.runtime.pathStrict": true
}
"#;

#[derive(Parser)]
#[command(
    name = "luamagnetar",
    version,
    about = "Lua 5.5 compiler and bundler for Magnetar bots"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create or updates a Lua Magnetar project
    Init {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Compile Lua files to bytecode and bundle into a Magnetar .wasm bot
    #[command(alias = "build")]
    Pack {
        #[arg(default_value = ".")]
        lua_dir: PathBuf,
        #[arg(default_value = "bot.wasm")]
        out_wasm: PathBuf,
        #[arg(long)]
        strip: bool,
    },
    /// Watch Lua files and rebuild automatically on changes
    Watch {
        /// Directory containing main.lua and modules
        #[arg(default_value = ".")]
        lua_dir: PathBuf,
        /// Output .wasm path
        #[arg(default_value = "bot.wasm")]
        out_wasm: PathBuf,
        /// Strip debug line numbers and local names from Lua bytecode
        #[arg(long)]
        strip: bool,
        /// Optional command to run after each successful build (e.g. -- magnetar view combat --bot bot.wasm)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Inspect bundled Lua modules and capacity inside a built .wasm bot
    Info {
        #[arg(default_value = "bot.wasm")]
        wasm_file: PathBuf,
    },
    /// Write LuaLS type definitions for magnetar:bot/io
    Types {
        #[arg(default_value = "library/magnetar_io.lua")]
        out_lua: PathBuf,
    },
}

struct CompilerHost {
    wasi: WasiCtx,
    table: ResourceTable,
}

impl WasiView for CompilerHost {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

struct BytecodeCompiler {
    rt: tokio::runtime::Runtime,
    store: Store<CompilerHost>,
    bindings: Compiler,
}

impl BytecodeCompiler {
    fn new() -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let mut config = Config::new();
        config
            .wasm_component_model(true)
            .wasm_component_model_async(true)
            .wasm_exceptions(true);

        let engine = Engine::new(&config).map_err(|e| e.to_string())?;
        let component =
            Component::from_binary(&engine, COMPILER_WASM).map_err(|e| format!("{e:?}"))?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p3::add_to_linker(&mut linker).map_err(|e| e.to_string())?;

        let host = CompilerHost {
            wasi: WasiCtxBuilder::new().build(),
            table: ResourceTable::new(),
        };
        let mut store = Store::new(&engine, host);
        let bindings = rt
            .block_on(Compiler::instantiate_async(&mut store, &component, &linker))
            .map_err(|e| format!("{e:?}"))?;
        Ok(Self {
            rt,
            store,
            bindings,
        })
    }

    fn compile(&mut self, source: &str, chunk_name: &str, strip: bool) -> Result<Vec<u8>, String> {
        self.rt
            .block_on(
                self.bindings
                    .call_compile(&mut self.store, source, chunk_name, strip),
            )
            .map_err(|e| format!("Wasm trap compiling {chunk_name}: {e}"))?
    }
}
fn format_usage(used: usize) -> String {
    format!(
        "{used} / {BUNDLE_CAPACITY} bytes ({:.1}%)",
        (used as f64 / BUNDLE_CAPACITY as f64) * 100.0
    )
}

fn main() -> ExitCode {
    let res = match Cli::parse().command {
        Commands::Init { dir } => {
            init_project(&dir).map(|()| println!("Initialized bot in {}", dir.display()))
        }
        Commands::Pack {
            lua_dir,
            out_wasm,
            strip,
        } => BytecodeCompiler::new()
            .and_then(|mut c| pack_bot(&mut c, &lua_dir, &out_wasm, strip))
            .map(|used| println!("Built {} [{}]", out_wasm.display(), format_usage(used))),
        Commands::Watch {
            lua_dir,
            out_wasm,
            strip,
            cmd,
        } => watch_bot(&lua_dir, &out_wasm, strip, &cmd),
        Commands::Info { wasm_file } => print_info(&wasm_file),
        Commands::Types { out_lua } => {
            if let Some(p) = out_lua.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = fs::create_dir_all(p);
            }
            fs::write(&out_lua, MAGNETAR_IO_LUA)
                .map(|()| println!("Wrote types to {}", out_lua.display()))
                .map_err(|e| e.to_string())
        }
    };
    if let Err(e) = res {
        eprintln!("Error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn init_project(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir.join("library")).map_err(|e| e.to_string())?;
    fs::create_dir_all(dir.join(".vscode")).map_err(|e| e.to_string())?;
    if !dir.join("main.lua").exists() {
        fs::write(dir.join("main.lua"), STARTER_MAIN_LUA).map_err(|e| e.to_string())?;
    }
    fs::write(dir.join("library/magnetar_io.lua"), MAGNETAR_IO_LUA).map_err(|e| e.to_string())?;
    if !dir.join(".vscode/settings.json").exists() {
        fs::write(dir.join(".vscode/settings.json"), VSCODE_SETTINGS_JSON)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn read_u32_le(buf: &[u8], pos: &mut usize) -> Result<usize, String> {
    let bytes: [u8; 4] = buf
        .get(*pos..*pos + 4)
        .ok_or("Corrupt bundle data")?
        .try_into()
        .unwrap();
    *pos += 4;
    Ok(u32::from_le_bytes(bytes) as usize)
}

fn print_info(wasm_file: &Path) -> Result<(), String> {
    let wasm = fs::read(wasm_file).map_err(|e| e.to_string())?;
    let offset = wasm
        .windows(BUNDLE_MAGIC.len())
        .position(|w| w == BUNDLE_MAGIC)
        .ok_or("Not a LuaMagnetar .wasm")?;
    let mut hdr_pos = offset + 16;
    let payload_len = read_u32_le(&wasm, &mut hdr_pos)?;
    let payload = wasm
        .get(hdr_pos..hdr_pos + payload_len)
        .ok_or("Truncated bundle")?;

    println!("File:     {} ({} bytes)", wasm_file.display(), wasm.len());
    println!("Bundle:   {}", format_usage(payload_len));
    if payload_len == 0 {
        println!("Modules:  0 (unpacked template)");
        return Ok(());
    }

    let mut pos = 0;
    let raw_count = read_u32_le(payload, &mut pos)?;
    let is_stripped = (raw_count & 0x8000_0000) != 0;
    let count = raw_count & 0x7FFF_FFFF;

    println!(
        "Debug:    {}",
        if is_stripped {
            "stripped (release)"
        } else {
            "included (line numbers)"
        }
    );
    println!("Modules:  {count}");
    for _ in 0..count {
        let nlen = read_u32_le(payload, &mut pos)?;
        let name = std::str::from_utf8(payload.get(pos..pos + nlen).ok_or("Bad name")?)
            .map_err(|_| "Bad UTF-8")?;
        pos += nlen;
        let clen = read_u32_le(payload, &mut pos)?;
        let raw = payload.get(pos..pos + clen).ok_or("Bad chunk")?;
        let chunk =
            std::str::from_utf8(raw.strip_suffix(&[0]).unwrap_or(raw)).map_err(|_| "Bad UTF-8")?;
        pos += clen;
        let dlen = read_u32_le(payload, &mut pos)?;
        pos += dlen;
        println!("  {:<20} {:<26} {} bytes", name, format!("({chunk})"), dlen);
    }
    Ok(())
}

struct WatchChild {
    child: Arc<Mutex<Option<Child>>>,
}

impl WatchChild {
    fn new(child: Arc<Mutex<Option<Child>>>) -> Self {
        Self { child }
    }

    fn stop(&self) {
        let child = {
            let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn is_running(&self) -> bool {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let Some(child) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(_)) => {
                *guard = None;
                false
            }
            _ => true,
        }
    }

    fn start(&self, cmd: &[String]) {
        self.stop();
        let Some((prog, args)) = cmd.split_first() else {
            return;
        };
        match std::process::Command::new(prog).args(args).spawn() {
            Ok(child) => {
                *self.child.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
            }
            Err(e) => eprintln!("[watch] Failed to run `{prog}`: {e}"),
        }
    }
}

impl Drop for WatchChild {
    fn drop(&mut self) {
        self.stop();
    }
}

fn is_relevant_lua_event(root: &Path, event: &Event) -> bool {
    if event.kind.is_access() {
        return false;
    }
    event.paths.iter().any(|p| {
        let in_ignored = p
            .strip_prefix(root)
            .unwrap_or(p)
            .components()
            .any(|c| matches!(c.as_os_str().to_str(), Some("library" | ".vscode")));
        !in_ignored && p.extension().is_some_and(|e| e == "lua")
    })
}

fn watch_bot(lua_dir: &Path, out_wasm: &Path, strip: bool, cmd: &[String]) -> Result<(), String> {
    if !lua_dir.is_dir() {
        return Err(format!("Directory not found: {}", lua_dir.display()));
    }

    let child_state: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let ctrlc_child = Arc::clone(&child_state);
    ctrlc::set_handler(move || {
        let child = {
            let mut guard = ctrlc_child.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
        eprintln!("\n[watch] Interrupted; stopped child process");
        std::process::exit(130);
    })
    .map_err(|e| format!("Failed to install Ctrl+C handler: {e}"))?;
    let child = WatchChild::new(child_state);

    let mut compiler = BytecodeCompiler::new()?;

    match build_bot(&mut compiler, lua_dir, strip) {
        Ok((wasm, used)) => {
            write_file_atomic(out_wasm, &wasm)?;
            println!(
                "[watch] Built {} [{}] — watching {} (Ctrl+C to stop)...",
                out_wasm.display(),
                format_usage(used),
                lua_dir.display()
            );
            child.start(cmd);
        }
        Err(e) => eprintln!("[watch] Build failed: {e}"),
    }

    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |res| {
        if let Ok(event) = res {
            let _ = tx.send(event);
        }
    })
    .map_err(|e| format!("Failed to initialize file watcher: {e}"))?;

    watcher
        .watch(lua_dir, RecursiveMode::Recursive)
        .map_err(|e| format!("Failed to watch {}: {e}", lua_dir.display()))?;

    loop {
        let Ok(event) = rx.recv() else { break };
        if !is_relevant_lua_event(lua_dir, &event) {
            continue;
        }

        // Debounce rapid multi-event editor saves (e.g. write temp + atomic rename)
        thread::sleep(Duration::from_millis(150));
        while rx.try_recv().is_ok() {}

        match build_bot(&mut compiler, lua_dir, strip) {
            Ok((wasm, used)) => {
                child.stop();
                if let Err(e) = write_file_atomic(out_wasm, &wasm) {
                    eprintln!("[watch] Failed to write {}: {e}", out_wasm.display());
                    continue;
                }
                println!(
                    "[watch] Rebuilt {} [{}]",
                    out_wasm.display(),
                    format_usage(used)
                );
                child.start(cmd);
            }
            Err(e) => {
                eprintln!("[watch] Build error: {e}");
                if child.is_running() {
                    eprintln!(
                        "[watch] Previous bot process is still running; {} was not updated",
                        out_wasm.display()
                    );
                } else {
                    eprintln!("[watch] {} was not updated", out_wasm.display());
                }
            }
        }
    }

    Ok(())
}

fn pack_bot(
    compiler: &mut BytecodeCompiler,
    lua_dir: &Path,
    out_wasm: &Path,
    strip: bool,
) -> Result<usize, String> {
    let (wasm, used) = build_bot(compiler, lua_dir, strip)?;
    write_file_atomic(out_wasm, &wasm)?;
    Ok(used)
}

fn build_bot(
    compiler: &mut BytecodeCompiler,
    lua_dir: &Path,
    strip: bool,
) -> Result<(Vec<u8>, usize), String> {
    if !lua_dir.is_dir() {
        return Err(format!("Directory not found: {}", lua_dir.display()));
    }
    let mut files = Vec::new();
    collect_lua_files(compiler, lua_dir, lua_dir, strip, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut sources_by_module: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (mod_name, chunk_name, _) in &files {
        let rel = chunk_name.strip_prefix('@').unwrap_or(chunk_name);
        sources_by_module
            .entry(mod_name.as_str())
            .or_default()
            .push(rel);
    }
    let duplicates: Vec<_> = sources_by_module
        .into_iter()
        .filter(|(_, sources)| sources.len() > 1)
        .collect();
    if !duplicates.is_empty() {
        let mut msg = String::from("Duplicate Lua module names:");
        for (mod_name, sources) in duplicates {
            msg.push_str(&format!("\n  {mod_name}: {}", sources.join(", ")));
        }
        return Err(msg);
    }

    if !files.iter().any(|(name, _, _)| name == "main") {
        return Err(format!(
            "Missing entrypoint: {}/main.lua",
            lua_dir.display()
        ));
    }

    let mut payload = Vec::new();
    let header_count = (files.len() as u32) | if strip { 0x8000_0000 } else { 0 };
    payload.extend_from_slice(&header_count.to_le_bytes());
    for (mod_name, chunk_name, bytecode) in &files {
        payload.extend_from_slice(&(mod_name.len() as u32).to_le_bytes());
        payload.extend_from_slice(mod_name.as_bytes());
        let mut c_chunk = chunk_name.as_bytes().to_vec();
        c_chunk.push(0);
        payload.extend_from_slice(&(c_chunk.len() as u32).to_le_bytes());
        payload.extend_from_slice(&c_chunk);
        payload.extend_from_slice(&(bytecode.len() as u32).to_le_bytes());
        payload.extend_from_slice(bytecode);
    }
    if payload.len() > BUNDLE_CAPACITY {
        return Err(format!(
            "Bundle ({} bytes) exceeds {} byte capacity",
            payload.len(),
            BUNDLE_CAPACITY
        ));
    }

    let wasm = patch_bundle(TEMPLATE_WASM, &payload)?;
    Ok((wasm, payload.len()))
}

const WASM_MAGIC: &[u8] = b"\0asm";
const COMPONENT_CORE_MODULE_SECTION_ID: u8 = 1;
const CORE_DATA_SECTION_ID: u8 = 11;
const CORE_DATA_COUNT_SECTION_ID: u8 = 12;
const BUNDLE_HEADER_BYTES: usize = 16 + 4;

#[derive(Default)]
struct LEBReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> LEBReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn read_byte(&mut self, what: &str) -> Result<u8, String> {
        let byte = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| format!("unexpected end of wasm while reading {what}"))?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_u32(&mut self, what: &str) -> Result<u32, String> {
        let mut result = 0u32;
        let mut shift = 0u32;
        for count in 0..5 {
            let byte = self.read_byte(what)?;
            let low = (byte & 0x7f) as u32;
            if count == 4 && low > 0x0f {
                return Err(format!("{what} LEB128 value overflows u32"));
            }
            result |= low << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(format!("{what} LEB128 value is too long"))
    }

    fn read_sleb_i32(&mut self, what: &str) -> Result<i32, String> {
        let mut result = 0i64;
        let mut shift = 0u32;
        for count in 0..5 {
            let byte = self.read_byte(what)?;
            let low = (byte & 0x7f) as i64;
            if count == 4 {
                let sign = (low & 0x08) != 0;
                if sign && (low & 0x70) != 0x70 {
                    return Err(format!("{what} signed LEB128 value overflows i32"));
                }
                if !sign && (low & 0x70) != 0 {
                    return Err(format!("{what} signed LEB128 value overflows i32"));
                }
            }
            result |= low << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                if shift < 32 && (byte & 0x40) != 0 {
                    result |= !0i64 << shift;
                } else if shift >= 32 && (result & (1i64 << 31)) != 0 {
                    result |= !0i64 << 32;
                }
                if result < i32::MIN as i64 || result > i32::MAX as i64 {
                    return Err(format!("{what} signed LEB128 value overflows i32"));
                }
                return Ok(result as i32);
            }
        }
        Err(format!("{what} signed LEB128 value is too long"))
    }

    fn read_bytes<'b>(&mut self, len: usize, what: &str) -> Result<&'b [u8], String>
    where
        'a: 'b,
    {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| format!("{what} length overflows"))?;
        let bytes = self
            .bytes
            .get(self.pos..end)
            .ok_or_else(|| format!("unexpected end of wasm while reading {what}"))?;
        self.pos = end;
        Ok(bytes)
    }

    fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }
}

fn write_uleb_u32(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn write_sleb_i32(out: &mut Vec<u8>, value: i32) {
    let mut value = value as i64;
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        let sign_bit_set = (byte & 0x40) != 0;
        let done = (value == 0 && !sign_bit_set) || (value == -1 && sign_bit_set);
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
}

struct RawSection<'a> {
    id: u8,
    payload: &'a [u8],
    raw: &'a [u8],
}

fn parse_sections<'a>(mut bytes: &'a [u8], what: &str) -> Result<Vec<RawSection<'a>>, String> {
    let mut sections = Vec::new();
    while !bytes.is_empty() {
        let section_start = bytes;
        let mut reader = LEBReader::new(bytes);
        let id = reader.read_byte(&format!("{what} section id"))?;
        let size = reader.read_u32(&format!("{what} section size"))? as usize;
        let payload_start = reader.pos;
        let payload_end = payload_start
            .checked_add(size)
            .ok_or_else(|| format!("{what} section size overflows"))?;
        if payload_end > bytes.len() {
            return Err(format!(
                "truncated {what} section {id}: declares {size} bytes, only {} remain",
                bytes.len() - payload_start
            ));
        }
        let raw = &section_start[..payload_end];
        sections.push(RawSection {
            id,
            payload: &bytes[payload_start..payload_end],
            raw,
        });
        bytes = &section_start[payload_end..];
    }
    Ok(sections)
}

fn encode_section(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 6);
    out.push(id);
    write_uleb_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataSegmentMode {
    ActiveMemory0,
    Passive,
    ActiveExplicit(u32),
}

struct ParsedDataSegment<'a> {
    mode: DataSegmentMode,
    offset: u32,
    content: &'a [u8],
    raw: &'a [u8],
}

fn parse_const_i32_offset_expr(reader: &mut LEBReader<'_>, what: &str) -> Result<u32, String> {
    let opcode = reader.read_byte(&format!("{what} offset expression"))?;
    if opcode != 0x41 {
        return Err(format!(
            "unsupported {what} offset expression opcode 0x{opcode:02x}; expected i32.const (0x41)"
        ));
    }
    let value = reader.read_sleb_i32(&format!("{what} offset"))?;
    let end_opcode = reader.read_byte(&format!("{what} offset expression end"))?;
    if end_opcode != 0x0b {
        return Err(format!(
            "unsupported {what} offset expression sequence; expected i32.const <addr>; end"
        ));
    }
    Ok(value as u32)
}

fn parse_data_segment<'a>(
    reader: &mut LEBReader<'a>,
    full: &'a [u8],
    index: usize,
) -> Result<ParsedDataSegment<'a>, String> {
    let raw_start = reader.pos;
    let flags = reader.read_u32(&format!("data segment {index} flags"))?;
    let (mode, offset) = match flags {
        0 => (
            DataSegmentMode::ActiveMemory0,
            parse_const_i32_offset_expr(reader, &format!("data segment {index}"))?,
        ),
        1 => (DataSegmentMode::Passive, 0),
        2 => {
            let memidx = reader.read_u32(&format!("data segment {index} memory index"))?;
            (
                DataSegmentMode::ActiveExplicit(memidx),
                parse_const_i32_offset_expr(reader, &format!("data segment {index}"))?,
            )
        }
        other => {
            return Err(format!(
                "unsupported data segment flags {other} in core module data segment {index}"
            ));
        }
    };
    let len = reader.read_u32(&format!("data segment {index} length"))? as usize;
    let content = reader.read_bytes(len, &format!("data segment {index} content"))?;
    let raw = &full[raw_start..reader.pos];
    Ok(ParsedDataSegment {
        mode,
        offset,
        content,
        raw,
    })
}

fn parse_data_section<'a>(payload: &'a [u8]) -> Result<(u32, Vec<ParsedDataSegment<'a>>), String> {
    let mut reader = LEBReader::new(payload);
    let count = reader.read_u32("data section segment count")?;
    let mut segments = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        segments.push(parse_data_segment(&mut reader, payload, index)?);
    }
    if !reader.remaining().is_empty() {
        return Err(format!(
            "data section has {} trailing bytes after {count} segments",
            reader.remaining().len()
        ));
    }
    Ok((count, segments))
}

fn encode_active_segment(offset: u32, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 16);
    write_uleb_u32(&mut out, 0); // flags = 0: active, memory 0, offset expr
    out.push(0x41); // i32.const
    write_sleb_i32(&mut out, offset as i32);
    out.push(0x0b); // end
    write_uleb_u32(&mut out, content.len() as u32);
    out.extend_from_slice(content);
    out
}

fn patch_bundle(template: &[u8], payload: &[u8]) -> Result<Vec<u8>, String> {
    if template.len() < 8 || &template[..4] != WASM_MAGIC {
        return Err("template is not a WebAssembly binary".to_string());
    }
    if payload.len() > BUNDLE_CAPACITY {
        return Err(format!(
            "Bundle ({} bytes) exceeds {} byte capacity",
            payload.len(),
            BUNDLE_CAPACITY
        ));
    }

    let component_sections = parse_sections(&template[8..], "component")?;
    let mut patched_component = Vec::with_capacity(template.len());
    patched_component.extend_from_slice(&template[..8]);

    let mut patched_modules = 0usize;
    for section in component_sections {
        if section.id == COMPONENT_CORE_MODULE_SECTION_ID
            && section.payload.len() >= 8
            && &section.payload[..4] == WASM_MAGIC
            && section
                .payload
                .windows(BUNDLE_MAGIC.len())
                .any(|w| w == BUNDLE_MAGIC)
        {
            if patched_modules > 0 {
                return Err("template has multiple core modules containing the bundle slot".into());
            }
            patched_modules += 1;
            let core_module = patch_core_module(section.payload, payload)?;
            patched_component.extend_from_slice(&encode_section(section.id, &core_module));
        } else {
            patched_component.extend_from_slice(section.raw);
        }
    }
    if patched_modules == 0 {
        return Err("Missing bundle slot in template core module".to_string());
    }
    Ok(patched_component)
}

fn patch_core_module(module: &[u8], payload: &[u8]) -> Result<Vec<u8>, String> {
    if module.len() < 8 || &module[..4] != WASM_MAGIC {
        return Err("nested core module is not a WebAssembly module".to_string());
    }
    let core_sections = parse_sections(&module[8..], "core module")?;

    let data_section_index = core_sections
        .iter()
        .position(|section| section.id == CORE_DATA_SECTION_ID)
        .ok_or("core module has no data section")?;
    if core_sections
        .iter()
        .filter(|section| section.id == CORE_DATA_SECTION_ID)
        .count()
        > 1
    {
        return Err("core module has multiple data sections".to_string());
    }

    let original_data_section = &core_sections[data_section_index];
    let (original_count, mut segments) = parse_data_section(original_data_section.payload)?;
    let mut rebuilt_segments: Vec<Vec<u8>> = Vec::with_capacity(segments.len() + 1);
    let mut suffix_segment: Option<Vec<u8>> = None;
    let mut patched = false;

    for (index, segment) in segments.drain(..).enumerate() {
        let searchable = matches!(
            segment.mode,
            DataSegmentMode::ActiveMemory0 | DataSegmentMode::ActiveExplicit(_)
        );
        let magic_offset = if searchable {
            segment
                .content
                .windows(BUNDLE_MAGIC.len())
                .position(|w| w == BUNDLE_MAGIC)
        } else {
            None
        };
        let Some(magic_idx) = magic_offset else {
            rebuilt_segments.push(segment.raw.to_vec());
            continue;
        };
        if patched {
            return Err("multiple data segments contain the bundle slot".to_string());
        }
        if let DataSegmentMode::ActiveExplicit(memidx) = segment.mode {
            if memidx != 0 {
                return Err(format!(
                    "bundle slot is in memory {memidx}; only memory 0 is supported"
                ));
            }
        }
        let slot_end = magic_idx
            .checked_add(BUNDLE_HEADER_BYTES + BUNDLE_CAPACITY)
            .ok_or("bundle slot offset overflow")?;
        if slot_end > segment.content.len() {
            return Err(format!(
                "data segment {index} at offset {} contains the bundle magic at byte {magic_idx} \
                 but is only {} bytes long (need at least {slot_end} bytes for the 16-byte magic, \
                 4-byte length, and {BUNDLE_CAPACITY}-byte buffer)",
                segment.offset,
                segment.content.len()
            ));
        }
        let mut prefix_content =
            Vec::with_capacity(magic_idx + BUNDLE_HEADER_BYTES + payload.len());
        prefix_content.extend_from_slice(&segment.content[..magic_idx + 16]);
        prefix_content.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        prefix_content.extend_from_slice(payload);

        let suffix_content = &segment.content[slot_end..];
        let suffix_offset = segment
            .offset
            .checked_add(slot_end as u32)
            .ok_or("bundle suffix memory offset overflow")?;

        rebuilt_segments.push(encode_active_segment(segment.offset, &prefix_content));
        if !suffix_content.is_empty() {
            suffix_segment = Some(encode_active_segment(suffix_offset, suffix_content));
        }
        patched = true;
    }
    if !patched {
        return Err("data section does not contain an active bundle segment".to_string());
    }
    // Append the suffix segment at the end instead of inserting it in place:
    // later data segments keep their indices, preserving any `memory.init` /
    // `data.drop` references in the core module.
    let suffix_added = suffix_segment.is_some();
    if let Some(suffix) = suffix_segment {
        rebuilt_segments.push(suffix);
    }

    let new_count = original_count
        .checked_add(if suffix_added { 1 } else { 0 })
        .ok_or("data segment count overflow")?;
    let mut data_payload = Vec::new();
    write_uleb_u32(&mut data_payload, new_count);
    for segment in &rebuilt_segments {
        data_payload.extend_from_slice(segment);
    }

    let mut out = Vec::with_capacity(module.len());
    out.extend_from_slice(&module[..8]);
    for (index, section) in core_sections.iter().enumerate() {
        if index == data_section_index {
            out.extend_from_slice(&encode_section(section.id, &data_payload));
        } else if section.id == CORE_DATA_COUNT_SECTION_ID {
            let mut reader = LEBReader::new(section.payload);
            let old_count = reader.read_u32("data count section count")?;
            if !reader.remaining().is_empty() {
                return Err("data count section has trailing bytes".to_string());
            }
            if old_count != original_count {
                return Err(format!(
                    "data count section declares {old_count} segments but data section has {original_count}"
                ));
            }
            let new_count = if suffix_added {
                old_count
                    .checked_add(1)
                    .ok_or("data count section count overflow")?
            } else {
                old_count
            };
            let mut count_payload = Vec::new();
            write_uleb_u32(&mut count_payload, new_count);
            out.extend_from_slice(&encode_section(section.id, &count_payload));
        } else {
            out.extend_from_slice(section.raw);
        }
    }
    Ok(out)
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if parent != Path::new(".") {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("Invalid output path: {}", path.display()))?
        .to_string_lossy();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{stamp}", std::process::id()));
    if let Err(e) = fs::write(&tmp_path, bytes) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to write {}: {e}", tmp_path.display()));
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to replace {}: {e}", path.display()));
    }
    Ok(())
}

fn collect_lua_files(
    compiler: &mut BytecodeCompiler,
    root: &Path,
    dir: &Path,
    strip: bool,
    out: &mut Vec<(String, String, Vec<u8>)>,
) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let path = entry.path();
        if path.is_dir()
            && !path
                .file_name()
                .is_some_and(|n| n == "library" || n == ".vscode")
        {
            collect_lua_files(compiler, root, &path, strip, out)?;
        } else if path.extension().is_some_and(|e| e == "lua") {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let base = rel.strip_suffix(".lua").unwrap().replace('/', ".");
            let mod_name = base.strip_suffix(".init").unwrap_or(&base).to_string();
            let chunk_name = format!("@{rel}");
            let src = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let src = src.strip_prefix('\u{feff}').unwrap_or(&src);
            let bytecode = compiler.compile(src, &chunk_name, strip)?;
            out.push((mod_name, chunk_name, bytecode));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BundleLayout<'a> {
        original_offset: u32,
        magic_idx: usize,
        prefix_before_magic: &'a [u8],
        suffix: &'a [u8],
        segment_count: usize,
        data_count: u32,
        data_count_present: bool,
    }

    fn bundle_layout(wasm: &[u8]) -> BundleLayout<'_> {
        let component_sections = parse_sections(&wasm[8..], "component").unwrap();
        let module = component_sections
            .iter()
            .find(|section| {
                section.id == COMPONENT_CORE_MODULE_SECTION_ID
                    && section.payload.starts_with(WASM_MAGIC)
                    && section
                        .payload
                        .windows(BUNDLE_MAGIC.len())
                        .any(|w| w == BUNDLE_MAGIC)
            })
            .expect("core module containing bundle")
            .payload;
        let core_sections = parse_sections(&module[8..], "core module").unwrap();
        let data_payload = core_sections
            .iter()
            .find(|section| section.id == CORE_DATA_SECTION_ID)
            .expect("data section")
            .payload;
        let (width, segments) = parse_data_section(data_payload).unwrap();
        let segment = segments
            .iter()
            .find(|segment| {
                matches!(segment.mode, DataSegmentMode::ActiveMemory0)
                    && segment
                        .content
                        .windows(BUNDLE_MAGIC.len())
                        .any(|w| w == BUNDLE_MAGIC)
            })
            .expect("active bundle segment");
        let magic_idx = segment
            .content
            .windows(BUNDLE_MAGIC.len())
            .position(|w| w == BUNDLE_MAGIC)
            .unwrap();
        let suffix_start = magic_idx + BUNDLE_HEADER_BYTES + BUNDLE_CAPACITY;
        assert!(suffix_start <= segment.content.len());
        let data_count_section = core_sections
            .iter()
            .find(|section| section.id == CORE_DATA_COUNT_SECTION_ID);
        let (data_count, data_count_present) = if let Some(section) = data_count_section {
            let mut reader = LEBReader::new(section.payload);
            (reader.read_u32("count").unwrap(), true)
        } else {
            (width, false)
        };
        BundleLayout {
            original_offset: segment.offset,
            magic_idx,
            prefix_before_magic: &segment.content[..magic_idx],
            suffix: &segment.content[suffix_start..],
            segment_count: segments.len(),
            data_count,
            data_count_present,
        }
    }

    #[test]
    fn patch_bundle_stores_payload_without_zero_padding() {
        let payload: Vec<u8> = (0..200u32).map(|i| (i * 7) as u8).collect();
        let layout = bundle_layout(TEMPLATE_WASM);
        let patched = patch_bundle(TEMPLATE_WASM, &payload).unwrap();

        assert!(patched.len() < TEMPLATE_WASM.len() - 500_000);

        let offset = patched
            .windows(BUNDLE_MAGIC.len())
            .position(|w| w == BUNDLE_MAGIC)
            .expect("magic in patched wasm");
        let mut pos = offset + 16;
        let payload_len = read_u32_le(&patched, &mut pos).unwrap();
        assert_eq!(payload_len, payload.len());
        assert_eq!(&patched[pos..pos + payload_len], payload.as_slice());

        let component_sections = parse_sections(&patched[8..], "component").unwrap();
        let module = component_sections
            .iter()
            .find(|section| {
                section.id == COMPONENT_CORE_MODULE_SECTION_ID
                    && section.payload.starts_with(WASM_MAGIC)
                    && section
                        .payload
                        .windows(BUNDLE_MAGIC.len())
                        .any(|w| w == BUNDLE_MAGIC)
            })
            .unwrap()
            .payload;
        let core_sections = parse_sections(&module[8..], "core module").unwrap();
        let data_payload = core_sections
            .iter()
            .find(|section| section.id == CORE_DATA_SECTION_ID)
            .unwrap()
            .payload;
        let (segment_count, segments) = parse_data_section(data_payload).unwrap();
        let data_count_section = core_sections
            .iter()
            .find(|section| section.id == CORE_DATA_COUNT_SECTION_ID);
        if let Some(section) = data_count_section {
            let mut reader = LEBReader::new(section.payload);
            assert_eq!(reader.read_u32("count").unwrap(), layout.data_count + 1);
            assert!(layout.data_count_present);
        } else {
            assert!(!layout.data_count_present);
        }
        assert_eq!(segment_count as usize, layout.segment_count + 1);
        let bundle_segment = segments
            .iter()
            .find(|segment| {
                matches!(segment.mode, DataSegmentMode::ActiveMemory0)
                    && segment
                        .content
                        .windows(BUNDLE_MAGIC.len())
                        .any(|w| w == BUNDLE_MAGIC)
            })
            .unwrap();
        assert_eq!(bundle_segment.offset, layout.original_offset);
        assert_eq!(
            &bundle_segment.content[..layout.magic_idx],
            layout.prefix_before_magic
        );
        let suffix_segments: Vec<_> = segments
            .iter()
            .filter(|segment| {
                segment.offset as usize
                    == layout.original_offset as usize
                        + layout.magic_idx
                        + BUNDLE_HEADER_BYTES
                        + BUNDLE_CAPACITY
            })
            .collect();
        assert_eq!(suffix_segments.len(), 1);
        assert_eq!(suffix_segments[0].content, layout.suffix);
    }

    #[test]
    fn patch_bundle_rejects_oversized_payload() {
        let payload = vec![0u8; BUNDLE_CAPACITY + 1];
        let err = patch_bundle(TEMPLATE_WASM, &payload).unwrap_err();
        assert!(err.contains("exceeds"));
    }

    #[test]
    fn patch_bundle_accepts_full_capacity_payload() {
        let payload: Vec<u8> = (0..BUNDLE_CAPACITY).map(|i| (i % 251) as u8).collect();
        let patched = patch_bundle(TEMPLATE_WASM, &payload).unwrap();
        let offset = patched
            .windows(BUNDLE_MAGIC.len())
            .position(|w| w == BUNDLE_MAGIC)
            .unwrap();
        let mut pos = offset + 16;
        assert_eq!(read_u32_le(&patched, &mut pos).unwrap(), BUNDLE_CAPACITY);
        assert_eq!(&patched[pos..pos + BUNDLE_CAPACITY], payload.as_slice());
    }
}
