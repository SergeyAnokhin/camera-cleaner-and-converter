@echo off
rem Build camclean (release). Cargo rebuilds only what changed; if nothing changed it returns instantly.
cargo build --release --manifest-path "%~dp0Cargo.toml" %*
exit /b %errorlevel%
