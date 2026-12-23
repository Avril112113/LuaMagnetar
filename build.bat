@echo off
setlocal

echo ==^> Building wasm32-wasip3 runtime...
pushd crates\runtime
cargo build --release || exit /b %errorlevel%
popd

echo ==^> Building wasm32-wasip3 compiler...
pushd crates\compiler
cargo build --release || exit /b %errorlevel%
popd

echo ==^> Building CLI...
pushd crates\cli
cargo build --release || exit /b 1
popd

copy /Y crates\cli\target\release\luamagnetar.exe luamagnetar.exe
