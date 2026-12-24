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

    let mut wasm = TEMPLATE_WASM.to_vec();
    let offset = wasm
        .windows(BUNDLE_MAGIC.len())
        .position(|w| w == BUNDLE_MAGIC)
        .ok_or("Missing bundle slot")?;
    wasm[offset + 16..offset + 20].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    wasm[offset + 20..offset + 20 + payload.len()].copy_from_slice(&payload);
    Ok((wasm, payload.len()))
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
