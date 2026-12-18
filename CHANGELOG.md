# Changelog

## 0.1.0

First release.

- `job run`, `ls`, `wait`, `logs`, `top`, `stop`, held jobs, runs on other machines (`--on`), and the dashboard (`job serve`).
- One-line install for Linux, macOS (`install.sh`) and Windows through WSL (`install.ps1`); static Linux binaries for x86_64 and aarch64, macOS binaries for both CPUs.
- `job install` starts the dashboard, opens it in a browser and prints its address; `job uninstall` removes what it wrote.
- Commands that are not built yet are hidden from `job --help` unless `python_cli` is configured.
