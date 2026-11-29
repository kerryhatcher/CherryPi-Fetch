#!/usr/bin/env bash
# Test scripts/check-plugin-versions.sh.
#
# Each case builds a throwaway repository tree with a chosen Cargo.toml and
# chosen plugin manifest versions, runs the real script against it, and checks
# the exit status. The matrix covers the SemVer 2.0.0 precedence rules, the
# Cargo-versus-manifest invariants, and the malformed-input paths.
#
# Usage: scripts/test-check-plugin-versions.sh
set -euo pipefail

script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/check-plugin-versions.sh"
if [ ! -f "$script" ]; then
  echo "error: $script is missing" >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

pass=0
failures=0

# write_version <path> <version> [shape]
# shape "marketplace" writes the nested .claude-plugin/marketplace.json form.
write_version() {
  local path=$1 version=$2 shape=${3:-plain}
  if [ "$shape" = "marketplace" ]; then
    printf '{\n  "plugins": [\n    { "name": "cherrypi-fetch", "version": "%s" }\n  ]\n}\n' \
      "$version" > "$path"
  else
    printf '{\n  "name": "cherrypi-fetch",\n  "version": "%s"\n}\n' "$version" > "$path"
  fi
}

# make_tree <root> <cargo-version> <manifest-version>
make_tree() {
  local root=$1 cargo=$2 manifest=$3
  mkdir -p "$root/plugins/pi" \
    "$root/plugins/claude-code/.claude-plugin" \
    "$root/plugins/codex/.codex-plugin" \
    "$root/.claude-plugin"
  printf '[package]\nname = "fixture"\nversion = "%s"\nedition = "2021"\n' \
    "$cargo" > "$root/Cargo.toml"
  write_version "$root/package.json" "$manifest"
  write_version "$root/plugins/pi/package.json" "$manifest"
  write_version "$root/plugins/claude-code/.claude-plugin/plugin.json" "$manifest"
  write_version "$root/plugins/codex/.codex-plugin/plugin.json" "$manifest"
  write_version "$root/.claude-plugin/marketplace.json" "$manifest" marketplace
}

# expect <pass|fail> <name> <cargo-version> <manifest-version> [override...]
# An override is "relative/path=version"; it replaces the version in that
# manifest only, which lets a case make the manifests disagree.
expect() {
  local want=$1 name=$2 cargo=$3 manifests=$4
  shift 4
  local root boundary output status=0
  boundary="$(mktemp -d "$work/case-XXXXXX")"
  root="$boundary/root"
  make_tree "$root" "$cargo" "$manifests"

  local override rel version path
  for override in "$@"; do
    rel="${override%%=*}"
    version="${override#*=}"
    path="$root/$rel"
    case "$rel" in
      *marketplace.json) write_version "$path" "$version" marketplace ;;
      *) write_version "$path" "$version" ;;
    esac
  done

  output="$(bash "$script" "$root" 2>&1)" || status=$?

  case "$want" in
    pass)
      if [ "$status" -ne 0 ]; then
        echo "FAIL: $name: expected success, got exit $status"
        printf '%s\n' "$output" | sed 's/^/    /'
        failures=$((failures + 1))
        return
      fi
      ;;
    fail)
      if [ "$status" -eq 0 ]; then
        echo "FAIL: $name: expected failure, got exit 0"
        printf '%s\n' "$output" | sed 's/^/    /'
        failures=$((failures + 1))
        return
      fi
      ;;
    *)
      echo "error: unknown expectation $want" >&2
      exit 1
      ;;
  esac
  pass=$((pass + 1))
}

# --- Core version comparison (numeric, not lexical) -------------------------
expect pass "equal versions" 0.2.0 0.2.0
expect pass "manifests ahead by major" 0.2.0 1.0.0
expect pass "manifests ahead by minor" 0.2.0 0.3.0
expect pass "manifests ahead by patch" 0.2.0 0.2.1
expect fail "manifests behind by minor" 0.2.0 0.1.9
expect fail "manifests behind by patch" 0.2.0 0.1.99
expect pass "minor 10 is above minor 9" 0.9.0 0.10.0
expect fail "minor 9 is below minor 10" 0.10.0 0.9.0
expect pass "patch 10 is above patch 9" 0.2.9 0.2.10
expect fail "patch 9 is below patch 10" 0.2.10 0.2.9

# --- Stable versus prerelease (the reported bug) ----------------------------
expect fail "stable cargo is ahead of rc manifests" 0.2.0 0.2.0-rc.1
expect fail "stable cargo is ahead of alpha manifests" 0.2.0 0.2.0-alpha
expect pass "rc cargo is behind stable manifests" 0.2.0-rc.1 0.2.0
expect pass "alpha cargo is behind stable manifests" 0.2.0-alpha 0.2.0
expect pass "prerelease equal" 0.2.0-rc.1 0.2.0-rc.1
expect fail "rc.1 is behind rc.2" 0.2.0-rc.2 0.2.0-rc.1
expect pass "rc.2 is ahead of rc.1" 0.2.0-rc.1 0.2.0-rc.2
expect fail "rc.2 is below rc.10" 0.2.0-rc.10 0.2.0-rc.2
expect pass "rc.10 is above rc.2" 0.2.0-rc.2 0.2.0-rc.10
expect fail "numeric prerelease identifiers compare numerically" 0.2.0-rc.10 0.2.0-rc.9

# --- The full precedence chain from SemVer 2.0.0 section 11 -----------------
chain=(
  0.2.0-alpha
  0.2.0-alpha.1
  0.2.0-alpha.beta
  0.2.0-beta
  0.2.0-beta.2
  0.2.0-beta.11
  0.2.0-rc.1
  0.2.0
)
index=0
while [ "$index" -lt "$(( ${#chain[@]} - 1 ))" ]; do
  lower="${chain[$index]}"
  higher="${chain[$((index + 1))]}"
  expect pass "chain: $lower < $higher" "$lower" "$higher"
  expect fail "chain: $higher > $lower" "$higher" "$lower"
  index=$((index + 1))
done
for version in "${chain[@]}"; do
  expect pass "chain: $version equals itself" "$version" "$version"
done

# --- Prerelease identifier ordering ----------------------------------------
expect fail "numeric identifier ranks below alphanumeric" 0.2.0-alpha 0.2.0-1
expect pass "numeric identifier is behind alphanumeric" 0.2.0-1 0.2.0-alpha
expect pass "alpha is below beta" 0.2.0-alpha 0.2.0-beta
expect fail "beta is above alpha" 0.2.0-beta 0.2.0-alpha
expect pass "a prefix list is below a longer list" 0.2.0-alpha 0.2.0-alpha.1
expect fail "a longer list is above a prefix list" 0.2.0-alpha.1 0.2.0-alpha
expect pass "ASCII order puts uppercase first" 0.2.0-Beta 0.2.0-alpha
expect fail "ASCII order is not case-insensitive" 0.2.0-beta 0.2.0-Beta
expect pass "hyphenated identifier extends its prefix" 0.2.0-rc 0.2.0-rc-1
expect fail "hyphenated identifier is above its prefix" 0.2.0-rc-1 0.2.0-rc
expect pass "prerelease core still compares numerically" 0.2.0-rc.1 0.10.0-rc.1
expect fail "prerelease core still compares numerically (behind)" 0.10.0-rc.1 0.2.0-rc.99

# --- Build metadata is ignored for precedence -------------------------------
expect pass "build metadata on cargo is ignored" 0.2.0+build.7 0.2.0
expect pass "build metadata on manifests is ignored" 0.2.0 0.2.0+build.7
expect pass "build metadata on both sides is ignored" 0.2.0+abc 0.2.0+xyz
expect fail "build metadata does not hide a lagging prerelease" 0.2.0+abc 0.2.0-rc.1
expect fail "build metadata does not hide a lagging core" 0.2.1+abc 0.2.0+abc

# --- Manifest agreement invariants -----------------------------------------
expect fail "manifests disagree above cargo" 0.2.0 0.2.0 \
  "plugins/pi/package.json=0.2.1"
expect fail "manifests disagree below cargo" 0.3.0 0.3.0 \
  "plugins/codex/.codex-plugin/plugin.json=0.2.0"
expect fail "marketplace disagrees" 0.2.0 0.2.0 \
  ".claude-plugin/marketplace.json=0.2.0-rc.1"
expect fail "a prerelease manifest disagrees" 0.2.0 0.2.0 \
  "package.json=0.2.0-rc.1"

# --- Malformed input -------------------------------------------------------
expect fail "two-component Cargo version is rejected" 0.2 0.2.0
expect fail "leading zero in a Cargo version is rejected" 0.02.0 0.2.0
expect fail "leading zero in a numeric identifier is rejected" 0.2.0-rc.01 0.2.0
expect fail "malformed manifest version is rejected" 0.2.0 "0.2.0-"

# --- Non-ASCII digits and trailing newlines must not parse ------------------
# \d in the old regex matched non-ASCII digits like U+0662, and $ matched
# just before a trailing newline. Both must be rejected.
expect fail "non-ASCII digits in a Cargo version are rejected" '1٢.2.3' 0.2.0
expect fail "non-ASCII digits in a manifest core are rejected" 0.2.0 '1٢.2.3'
expect fail "non-ASCII digits in a prerelease are rejected" 0.2.0 '0.2.0-rc.1٢'
expect fail "trailing newline in a manifest version is rejected" 0.2.0 '0.2.0\n'

# --- Empty build and prerelease identifiers ---------------------------------
expect fail "empty build metadata is rejected" 0.2.0 '0.2.0+'
expect fail "an empty build identifier is rejected" 0.2.0 '0.2.0+a..b'
expect fail "an empty prerelease identifier is rejected" 0.2.0 '0.2.0-a..b'

# --- Manifests differing only in build metadata still disagree --------------
expect fail "manifests differing only in build metadata disagree" 0.2.0 0.2.0 \
  "plugins/pi/package.json=0.2.0+build.1"

# --- Arbitrarily long numeric identifiers (no int() conversion) -------------
# Numeric identifiers compare by (length, digits) so that identifiers longer
# than sys.int_max_str_digits (4300 digits) cannot crash the comparison.
huge4301="$(printf '1%.0s' $(seq 1 4301))"
huge4302="${huge4301}1"
expect pass "4301-digit patch outranks 0" 0.2.0 "0.2.$huge4301"
expect fail "0 patch is below a 4301-digit patch" "0.2.$huge4301" 0.2.0
expect pass "equal 4301-digit numeric identifiers" \
  "0.2.0-rc.$huge4301" "0.2.0-rc.$huge4301"
expect pass "4302-digit identifier outranks 4301-digit" \
  "0.2.0-rc.$huge4301" "0.2.0-rc.$huge4302"
expect fail "4301-digit identifier is below 4302-digit" \
  "0.2.0-rc.$huge4302" "0.2.0-rc.$huge4301"

# Missing manifest file.
boundary="$(mktemp -d "$work/case-XXXXXX")"
make_tree "$boundary/root" 0.2.0 0.2.0
rm "$boundary/root/plugins/pi/package.json"
status=0
output="$(bash "$script" "$boundary/root" 2>&1)" || status=$?
if [ "$status" -eq 0 ]; then
  echo "FAIL: missing manifest: expected failure, got exit 0"
  printf '%s\n' "$output" | sed 's/^/    /'
  failures=$((failures + 1))
else
  pass=$((pass + 1))
fi

# The empty repository root has no manifests at all.
status=0
output="$(bash "$script" "$work/empty" 2>&1)" || status=$?
if [ "$status" -eq 0 ]; then
  echo "FAIL: missing manifests: expected failure, got exit 0"
  printf '%s\n' "$output" | sed 's/^/    /'
  failures=$((failures + 1))
else
  pass=$((pass + 1))
fi

# --- The repository itself --------------------------------------------------
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
echo "checking the repository at $repo_root"
if bash "$script" "$repo_root"; then
  pass=$((pass + 1))
else
  echo "FAIL: the repository's own versions do not pass"
  failures=$((failures + 1))
fi

echo
if [ "$failures" -ne 0 ]; then
  echo "$failures case(s) failed, $pass passed"
  exit 1
fi
echo "all $pass cases passed"
