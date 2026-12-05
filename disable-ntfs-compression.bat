@echo off
setlocal enabledelayedexpansion

:: Check administrator privileges
net session >nul 2>&1
if %errorlevel% neq 0 (
    echo [ERROR] Please run this script as Administrator.
    pause
    exit /b 1
)

set "INI_FILE=%~dp0config.ini"
if not exist "%INI_FILE%" (
    echo [ERROR] config.ini not found next to this script.
    pause
    exit /b 1
)

set "IN_PATHS=0"
for /f "usebackq tokens=* delims=" %%L in ("%INI_FILE%") do (
    set "LINE=%%L"
    if "!LINE!"=="[paths]" (
        set "IN_PATHS=1"
    ) else if "!LINE:~0,1!"=="[" (
        set "IN_PATHS=0"
    ) else if !IN_PATHS!==1 (
        if not "!LINE:~0,1!"==";" if not "!LINE:~0,1!"=="#" (
            call :ClearTree "!LINE!"
        )
    )
)

echo Done.
pause
exit /b 0

:ClearTree
call set "TARGET=%~1"

:: Trim trailing backslash if not a drive root (e.g. D:\)
if "!TARGET:~-1!"=="\" if not "!TARGET:~3,1!"=="" set "TARGET=!TARGET:~0,-1!"

if not exist "!TARGET!" (
    echo [SKIP] Not found: !TARGET!
    exit /b 0
)

:: 1. Walk UP through ancestor directories up to drive root
set "CUR=!TARGET!"
:WalkUp
echo [UP]   Clearing folder compression flag: !CUR!
compact /u "!CUR!" >nul 2>&1
if "!CUR:~3,1!"=="" goto WalkDown
for %%A in ("!CUR!") do set "PARENT=%%~dpA"
if "!PARENT:~3,1!"=="" (
    set "CUR=!PARENT!"
) else (
    set "CUR=!PARENT:~0,-1!"
)
goto WalkUp

:: 2. Walk DOWN through existing subdirectories inside target
:WalkDown
echo [DOWN] Clearing folder compression flag inside: !TARGET!
for /d /r "!TARGET!" %%D in (*) do (
    compact /u "%%D" >nul 2>&1
)
exit /b 0