#!/bin/bash
set -euo pipefail

# Build and smoke-test on the target's native host from a clean tracked checkout.
# Apple Silicon macOS may also cross-compile x86_64-apple-darwin archives.
git diff --quiet HEAD -- || { printf '%s\n' 'Commit tracked changes before packaging.' >&2; exit 1; }
case "$(uname -s):$(uname -m)" in
    Linux:x86_64) release_native=x86_64-unknown-linux-musl ;;
    Darwin:arm64) release_native=aarch64-apple-darwin ;;
    Darwin:x86_64) release_native=x86_64-apple-darwin ;;
    *) printf '%s\n' 'Unsupported release host.' >&2; exit 1 ;;
esac
if (( $# > 1 )); then
    printf 'Usage: %s [target]\n' "$0" >&2
    exit 1
fi
release_target=${1:-$release_native}
release_cross=0
if [[ "$release_target" != "$release_native" ]]; then
    if [[ "$release_native" == aarch64-apple-darwin && "$release_target" == x86_64-apple-darwin ]]; then
        release_cross=1
    else
        printf 'Build and validate %s on its native host (this host: %s).\n' "$release_target" "$release_native" >&2
        exit 1
    fi
fi
release_tar=tar
if [[ "$release_target" == *-apple-darwin ]]; then
    release_tar=gtar
fi
command -v "$release_tar" >/dev/null || { printf '%s\n' 'GNU tar is required (brew install gnu-tar on macOS).' >&2; exit 1; }
release_sha256() {
    if command -v sha256sum >/dev/null; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}
cargo build --release --locked --target "$release_target"
release_binary="target/$release_target/release/radio"
release_format=$(file "$release_binary")
printf '%s\n' "$release_format"
case "$release_target" in
    x86_64-unknown-linux-musl)
        grep -Eq 'ELF 64-bit.*x86-64.*static(ally linked|-pie linked)' <<< "$release_format" ;;
    aarch64-apple-darwin)
        test "$(lipo -archs "$release_binary")" = arm64 ;;
    x86_64-apple-darwin)
        test "$(lipo -archs "$release_binary")" = x86_64 ;;
esac
if (( release_cross )); then
    release_version=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' Cargo.toml | head -1)
else
    release_version=$("$release_binary" --version | awk '{print $2}')
fi
case "$release_version" in
    ''|*[!0-9A-Za-z.+-]*) printf '%s\n' 'Invalid release version.' >&2; exit 1 ;;
esac
release_name="radio-cli-v$release_version-$release_target"
mkdir -p target/dist
release_staging=$(mktemp -d target/dist/.package.XXXXXX)
trap 'rm -rf -- "$release_staging"' EXIT
release_dir="$release_staging/$release_name"
mkdir -p "$release_dir/completions" "$release_dir/man"
cp "$release_binary" "$release_dir/radio"
git archive HEAD README.md README.zh-CN.md LICENSE CHANGELOG.md CONTRIBUTING.md SECURITY.md config.example.toml assets/demo.svg \
    docs/agent-skills.md docs/agent-skills.zh-CN.md \
    docs/configuration.md docs/configuration.zh-CN.md \
    docs/installation.md docs/installation.zh-CN.md \
    docs/recording.md docs/recording.zh-CN.md \
    docs/podcasts.md docs/podcasts.zh-CN.md \
    docs/troubleshooting.md docs/troubleshooting.zh-CN.md \
    docs/json-contract.md docs/json-contract.zh-CN.md \
    skills \
    locales/LICENSE.unicode | tar -x -C "$release_dir"
if (( release_cross )); then
    if [[ -n "${RADIO_HOST_BINARY:-}" ]]; then
        release_host_binary=$RADIO_HOST_BINARY
        test -x "$release_host_binary" || {
            printf 'RADIO_HOST_BINARY is not executable: %s\n' "$release_host_binary" >&2
            exit 1
        }
    else
        # Build the native host binary from this clean HEAD checkout using the
        # fast dev profile so completions and man match the exact source
        # without incurring a redundant release LTO build.
        cargo build --locked --bin radio
        release_host_binary="target/debug/radio"
    fi
    test "$("$release_host_binary" --version)" = "radio $release_version"
    for release_shell in bash zsh fish; do
        "$release_host_binary" --lang en completions "$release_shell" > "$release_dir/completions/radio.$release_shell"
    done
    mv "$release_dir/completions/radio.zsh" "$release_dir/completions/_radio"
    "$release_host_binary" --lang en man > "$release_dir/man/radio.1"
else
    for release_shell in bash zsh fish; do
        "$release_binary" --lang en completions "$release_shell" > "$release_dir/completions/radio.$release_shell"
    done
    mv "$release_dir/completions/radio.zsh" "$release_dir/completions/_radio"
    "$release_binary" --lang en man > "$release_dir/man/radio.1"
fi
{
    git rev-parse HEAD
    git rev-parse 'HEAD^{tree}'
    rustc --version
    printf 'target: %s\n' "$release_target"
    printf 'host: %s\n' "$(uname -srm)"
    printf '%s\n' "$release_format"
    printf '%s\n' "cargo build --release --locked --target $release_target"
    release_sha256 Cargo.lock
} > "$release_dir/BUILDINFO"
while IFS= read -r -d '' release_file; do
    test -s "$release_file" || { printf 'Empty release file: %s\n' "$release_file" >&2; exit 1; }
done < <(find "$release_dir" -type f -print0)
release_epoch=$(git show -s --format=%ct HEAD)
"$release_tar" --sort=name --mtime="@$release_epoch" --owner=0 --group=0 --numeric-owner \
    -cf - -C "$release_staging" "$release_name" | gzip -n > "target/dist/$release_name.tar.gz"
mkdir "$release_staging/check"
"$release_tar" -xf "target/dist/$release_name.tar.gz" -C "$release_staging/check"
release_extracted="$release_staging/check/$release_name/radio"
test -x "$release_extracted"
if (( release_cross )); then
    printf '%s\n' "Skipping foreign-architecture execution check on $release_native host."
else
    test "$("$release_extracted" --version)" = "radio $release_version"
    : > "$release_staging/doctor.toml"
    "$release_extracted" --lang en --config "$release_staging/doctor.toml" \
        --data-dir "$release_staging/doctor-data" doctor
fi
(cd target/dist && release_sha256 "radio-cli-v$release_version-"*.tar.gz > SHA256SUMS)
# Only this task-owned, version-validated output directory is replaced.
rm -rf -- "target/dist/$release_name"
mv "$release_dir" "target/dist/$release_name"
printf '%s\n' "target/dist/$release_name.tar.gz"
