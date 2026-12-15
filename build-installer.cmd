@echo off
rem Builds dist\RustCordSetup-<version>.exe AND dist\rustcord.exe with .sha256
rem checksums for GitHub Releases (https://github.com/AyoubBourhfella/RustCord).
setlocal
cd /d "%~dp0"

rem Ensure CMake (needed by libopus-sys) is on PATH when running outside a VS Developer Prompt.
rem Keep these checks outside parenthesized blocks because %PATH% contains "(x86)".
where cmake >nul 2>nul
if not errorlevel 1 goto :cmake_ok
if exist "C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe" set "PATH=C:\Program Files (x86)\Microsoft Visual Studio\18\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin;%PATH%" & goto :cmake_ok
if exist "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe" set "PATH=C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin;%PATH%" & goto :cmake_ok
if exist "C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe" set "PATH=C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin;%PATH%" & goto :cmake_ok
if exist "C:\Program Files\Microsoft Visual Studio\2022\Professional\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe" set "PATH=C:\Program Files\Microsoft Visual Studio\2022\Professional\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin;%PATH%" & goto :cmake_ok
if exist "C:\Program Files\CMake\bin\cmake.exe" set "PATH=C:\Program Files\CMake\bin;%PATH%" & goto :cmake_ok
:cmake_ok

rem Paths on the building PC (its user folder, where the code is) stay out of
rem the programs: file names in panic messages start at "~" or "rustcord".
set "REMAP=--config "build.rustflags=['--remap-path-prefix=%USERPROFILE%=~','--remap-path-prefix=%CD%=rustcord']""
rem (The same for C code built along the way, such as Opus: MSVC's file-name trim,
rem skipped when USERPROFILE contains spaces so CMake/cl.exe doesn't split the flag.)
if "%USERPROFILE: =%"=="%USERPROFILE%" set "CFLAGS=/d1trimfile:%USERPROFILE%\"

rem The registry's address (server\README.md) is built in from the environment
rem variable RUSTCORD_REGISTRY_URL or, without it, from the first line of
rem registry-url.local (a file that stays on this PC). Neither: no registry.
if not defined RUSTCORD_REGISTRY_URL if exist registry-url.local set /p RUSTCORD_REGISTRY_URL=<registry-url.local
if defined RUSTCORD_REGISTRY_URL (echo Registry: built in) else (echo Registry: none)

cargo build --release %REMAP% -p rustcord || exit /b 1
cargo build --release %REMAP% -p rustcord-setup --bin rustcord-uninstall --bin rustcord-pack || exit /b 1
target\release\rustcord-pack.exe || exit /b 1
cargo build --release %REMAP% -p rustcord-setup --bin rustcord-setup || exit /b 1

rem The installer's name carries the version (the workspace's, in Cargo.toml).
set "VER="
for /f "tokens=2 delims== " %%v in ('findstr /b /c:"version = " Cargo.toml') do if not defined VER set "VER=%%~v"
if not defined VER (echo Couldn't read the version from Cargo.toml & exit /b 1)

if not exist dist mkdir dist
copy /y target\release\rustcord.exe "dist\rustcord.exe" >nul || exit /b 1
copy /y target\release\rustcord-setup.exe "dist\RustCordSetup-%VER%.exe" >nul || exit /b 1
powershell -NoProfile -Command "$h = (Get-FileHash -Algorithm SHA256 'dist\rustcord.exe').Hash.ToLower(); Set-Content -NoNewline -Encoding ascii 'dist\rustcord.exe.sha256' ($h + '  rustcord.exe')" || exit /b 1
powershell -NoProfile -Command "$h = (Get-FileHash -Algorithm SHA256 'dist\RustCordSetup-%VER%.exe').Hash.ToLower(); Set-Content -NoNewline -Encoding ascii 'dist\RustCordSetup-%VER%.exe.sha256' ($h + '  RustCordSetup-%VER%.exe')" || exit /b 1
echo.
echo Built dist\rustcord.exe and dist\RustCordSetup-%VER%.exe
type "dist\rustcord.exe.sha256"
echo.
type "dist\RustCordSetup-%VER%.exe.sha256"
echo.
