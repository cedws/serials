default:
    @just --list

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

lint:
    cargo clippy --workspace --all-targets --locked -- -D warnings

test:
    cargo test --workspace --all-targets --locked -- --test-threads=1

check: fmt-check lint test gui-check

# Build and sign the release VMM.
build:
    cargo xtask build

# Assemble and sign target/Serials.app (the VMM and its software TPM).
bundle:
    cargo xtask bundle

# Build and sign the Manager app (target/Serials Manager.app).
gui:
    cargo xtask gui

# The Manager app's tests.
gui-check:
    cargo xtask gui-check

# Boot the installed Windows guest; `install` and `legacy` boot the install image.
run mode="":
    cargo xtask run {{quote(mode)}}

# Build the unattended install image from a Windows ARM64 ISO.
prepare-media iso:
    cargo xtask prepare-media {{quote(iso)}}

# The sandboxed VM store: just store import disk/windows.img < windows.img
store *args:
    cargo xtask store {{args}}

# One-off: a local code-signing certificate. Without a real identity macOS lets
# other processes read the VM's container.
signing-identity:
    cargo xtask signing-identity

login:
    cargo xtask login

sac command:
    cargo xtask sac {{quote(command)}}

stop:
    cargo xtask stop

reboot:
    cargo xtask reboot

logs:
    cargo xtask logs
