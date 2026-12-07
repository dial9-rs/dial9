#!/bin/bash
set -e

# Simulate docs.rs build for dial9-tokio-telemetry packages
# Usage:
#   ./scripts/check-docsrs.sh              # Run on all workspace packages
#   ./scripts/check-docsrs.sh <pkg_name>   # Run on specific package

# Determine the target to use based on installed nightly targets
TARGET=$(rustup target list --installed --toolchain nightly | head -1)

# A packaged crate has its workspace paths rewritten to registry dependencies.
# Overlay publishable workspace crates so docs checks use the local versions
# that will be released together, while retaining the packaged crate's isolated
# feature resolution.
WORKSPACE_METADATA=$(cargo metadata --no-deps --format-version 1)
LOCAL_OVERRIDES="$(pwd)/target/docsrs-local-overrides.toml"
# One target directory for every package's docs build. Each packaged crate
# still resolves its own features; sharing only lets the dependencies those
# builds have in common compile once instead of once per package.
DOCSRS_TARGET_DIR="${DOCSRS_TARGET_DIR:-$(pwd)/target/docsrs}"
mkdir -p "$(dirname "$LOCAL_OVERRIDES")"
jq -r '
    ["[patch.crates-io]"] +
    [.packages[]
        | select(.publish == null or (.publish | length) > 0)
        | "\(.name) = { path = \((.manifest_path | sub("/Cargo.toml$"; "")) | @json) }"
    ]
    | .[]
' <<< "$WORKSPACE_METADATA" > "$LOCAL_OVERRIDES"

check_package() {
    local pkg_name=$1
    local pkg_version=$2
    echo "→ Checking docs.rs build for $pkg_name..."
    
    # cargo package + docs-rs on the packaged crate catches workspace unification bugs.
    # Falls back to building directly from the workspace when cargo package fails
    # (e.g. unpublished crates or features not yet on crates.io).
    if cargo package -p "$pkg_name" --allow-dirty 2>/dev/null; then
        local package_dir="target/package/$pkg_name-$pkg_version"
        # cargo-docs-rs launches Cargo again internally, so put the overlays
        # where that nested invocation discovers them.
        mkdir -p "$package_dir/.cargo"
        cp "$LOCAL_OVERRIDES" "$package_dir/.cargo/config.toml"
        (cd "$package_dir" && cargo +nightly docs-rs --target "$TARGET" --target-dir "$DOCSRS_TARGET_DIR")
    else
        echo "  ⚠ cargo package failed, falling back to workspace build"
        cargo +nightly docs-rs -p "$pkg_name" --target "$TARGET" --target-dir "$DOCSRS_TARGET_DIR"
    fi
}

if [ $# -eq 0 ]; then
    # Run on all workspace packages (skip packages with publish = false)
    packages=$(echo "$WORKSPACE_METADATA" | \
        jq -r '.packages[] | select(.publish == null or (.publish | length) > 0) | "\(.name) \(.version)"')
    
    while IFS= read -r line; do
        pkg_name=$(echo "$line" | cut -d' ' -f1)
        pkg_version=$(echo "$line" | cut -d' ' -f2)
        check_package "$pkg_name" "$pkg_version"
    done <<< "$packages"
else
    # Run on specific package
    pkg_name=$1
    pkg_version=$(echo "$WORKSPACE_METADATA" | \
        jq -r ".packages[] | select(.name == \"$pkg_name\") | .version")
    
    if [ -z "$pkg_version" ]; then
        echo "Error: Package $pkg_name not found in workspace"
        exit 1
    fi
    
    check_package "$pkg_name" "$pkg_version"
fi

echo "✓ All docs.rs checks passed!"
