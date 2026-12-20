@echo off
rem Build if the sources changed (cargo checks that itself), then run camclean (release).
rem Arguments are passed through to the program: build-run help
cd /d "%~dp0"
cargo run --release -- %*
exit /b %errorlevel%
