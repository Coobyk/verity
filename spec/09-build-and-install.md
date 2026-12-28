# 09 — Build and install (Blood port)

Toolchain: Blood 0.0.24 (pinned in `blood/workspace.blood`).

```sh
cd blood
blood pkg fetch
blood check
blood test
blood build verity.cli.main -o ./build/verity
./build/verity --version      # verity 0.1.0 (Blood rewrite)
```

One-shot dev/CI gate: `bash scripts/check.sh` (pkg fetch + check + test).

Requirements: `blood` toolchain, clang, `ffmpeg` for voice notes,
`7z` or `tar` for backups, `tailscale` for the tailnet surface, `curl`/`tar`
for the voice model installer.

CI (already present): `.github/workflows/blood.yml` runs the check script on
push/PR.

The original Rust workspace remains the source of truth at the repository
root and is not removed by this port.
