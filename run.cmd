@echo off
rem Run the already-built camclean (release) WITHOUT building. Arguments are passed through: run help
cd /d "%~dp0"
set "EXE=%~dp0target\release\camclean.exe"
if not exist "%EXE%" (
  echo [run] No build found: %EXE%
  echo [run] Run build.cmd first, or use build-run.cmd.
  exit /b 1
)
"%EXE%" %*
exit /b %errorlevel%
