@echo off
cd /d "%~dp0"

where cargo >nul 2>&1
if %ERRORLEVEL% NEQ 0 (
    echo [ERRO] Cargo / Rust nao encontrado no PATH.
    echo Instale em: https://rustup.rs/
    exit /b 1
)

echo [1/3] Compilando workspace Rust (release)...
cargo build --release --workspace
if %ERRORLEVEL% NEQ 0 (
    echo [ERRO] Falha na compilacao Rust.
    exit /b 1
)

if not exist "..\bin-rust" mkdir "..\bin-rust"
copy /Y "target\release\RoxyRoom.exe" "..\bin-rust\RoxyRoom.exe" >nul
copy /Y "target\release\RoxyAudioHelper.exe" "..\bin-rust\RoxyAudioHelper.exe" >nul
if not exist "..\bin-rust\web" mkdir "..\bin-rust\web"
xcopy /E /I /Y "..\web" "..\bin-rust\web" >nul

echo [2/3] Copiando RoxyAudioHelper.exe para LOCALAPPDATA\RoxyRoom...
if not exist "%LOCALAPPDATA%\RoxyRoom" mkdir "%LOCALAPPDATA%\RoxyRoom"
copy /Y "target\release\RoxyAudioHelper.exe" "%LOCALAPPDATA%\RoxyRoom\RoxyAudioHelper.exe" >nul

echo [3/3] Concluido!
echo Executavel principal: bin-rust\RoxyRoom.exe
echo Helper de audio (Vencord): bin-rust\RoxyAudioHelper.exe
