#!/usr/bin/env bash
# Check that every distributed manifest carries the crate's version.
#
# A pre-release branch can have manifests ahead of Cargo.toml: for example
# Cargo 0.2.0 with 0.3.0 manifests that wait for the release. The manifests
# must always agree with each other. Once Cargo.toml reaches a manifest
# version, every manifest must equal it, and it may never be behind.
#
# Versions are compared with SemVer 2.0.0 section 11 precedence rather than as
# strings, so 0.2.0 outranks 0.2.0-rc.1 and 0.10.0 outranks 0.9.0:
#
#   * MAJOR, MINOR and PATCH compare numerically.
#   * A version without a prerelease outranks every prerelease of the same
#     core version: 0.2.0-rc.1 < 0.2.0.
#   * Prerelease identifiers compare left to right. Numeric identifiers
#     compare numerically and rank below alphanumeric ones, which compare in
#     ASCII order. The shorter list is lower when all shared identifiers are
#     equal: 0.2.0-alpha < 0.2.0-alpha.1 < 0.2.0-alpha.beta < 0.2.0-beta <
#     0.2.0-beta.2 < 0.2.0-beta.11 < 0.2.0-rc.1 < 0.2.0.
#   * Build metadata (+...) is ignored for precedence.
#
# Usage: scripts/check-plugin-versions.sh [repo-root]
set -euo pipefail

root="${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
cargo_toml="$root/Cargo.toml"

cargo_version="$(
  sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$cargo_toml" | head -n 1
)"
if [ -z "$cargo_version" ]; then
  echo "error: could not read the [package] version from $cargo_toml" >&2
  exit 1
fi

python3 - "$root" "$cargo_version" <<'PY'
import json
import re
import sys
from pathlib import Path

root = Path(sys.argv[1])
cargo_version = sys.argv[2]

# SemVer 2.0.0's grammar. Build metadata is matched so that it can be
# rejected when malformed, but it takes no part in precedence.
#
# Digits are written [0-9], not \d, because \d also matches non-ASCII digits
# such as U+0662 (Arabic-Indic two). The pattern is anchored with
# re.fullmatch() instead of ^...$ because $ also matches just before a
# trailing newline, which would let "0.2.0\n" through.
SEMVER = re.compile(
    r"(?P<major>0|[1-9][0-9]*)"
    r"\.(?P<minor>0|[1-9][0-9]*)"
    r"\.(?P<patch>0|[1-9][0-9]*)"
    r"(?:-(?P<prerelease>"
    r"(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*"
    r"))?"
    r"(?:\+(?:[0-9A-Za-z-]+)(?:\.[0-9A-Za-z-]+)*)?"
)


def numeric_key(identifier: str):
    """Order a numeric identifier by value without int().

    Valid numeric identifiers never have a leading zero, so comparing
    (length, digits) is the same as comparing by value. It also works for
    identifiers too long for int() under sys.int_max_str_digits.
    """
    return (len(identifier), identifier)


def parse(version: str):
    """Split a version into (core, prerelease identifiers)."""
    match = SEMVER.fullmatch(version)
    if not match:
        sys.exit(f"error: {version!r} is not a SemVer 2.0.0 version")
    core = tuple(
        numeric_key(part) for part in (match["major"], match["minor"], match["patch"])
    )
    prerelease = match["prerelease"]
    return core, prerelease.split(".") if prerelease else None


def precedence(version: str):
    """A sort key for SemVer 2.0.0 precedence; build metadata is ignored."""
    core, prerelease = parse(version)
    if prerelease is None:
        # Rank above every prerelease of the same core version. The leading
        # tag keeps this tuple comparable with the identifier tuples below.
        return (core, ((2, 0, "", ""),))
    identifiers = tuple(
        # Numeric identifiers rank below alphanumeric ones, which compare in
        # ASCII order. A leading zero would compare numerically, but the
        # grammar only allows it inside an alphanumeric identifier.
        (0, *numeric_key(identifier), "")
        if identifier.isdigit()
        else (1, 0, "", identifier)
        for identifier in prerelease
    )
    return (core, identifiers)


versions = {}
for rel in (
    "package.json",
    "plugins/pi/package.json",
    "plugins/claude-code/.claude-plugin/plugin.json",
    "plugins/codex/.codex-plugin/plugin.json",
):
    path = root / rel
    if not path.is_file():
        sys.exit(f"error: missing {rel}")
    versions[rel] = json.loads(path.read_text())["version"]

marketplace = root / ".claude-plugin/marketplace.json"
entry = json.loads(marketplace.read_text())["plugins"][0]
versions[".claude-plugin/marketplace.json plugins[0]"] = entry["version"]

# The manifests must agree exactly, including any build metadata.
if len(set(versions.values())) != 1:
    for rel, version in versions.items():
        print(f"  {rel}: {version}")
    sys.exit("error: the plugin manifests disagree with each other")

manifest_version = next(iter(versions.values()))
cargo_precedence = precedence(cargo_version)
manifest_precedence = precedence(manifest_version)

if cargo_precedence == manifest_precedence:
    if cargo_version == manifest_version:
        print(f"versions match: {cargo_version}")
    else:
        print(f"versions match by precedence: {cargo_version} == {manifest_version}")
elif cargo_precedence > manifest_precedence:
    sys.exit(
        f"error: Cargo.toml is {cargo_version} but the plugin manifests are "
        f"{manifest_version}; update every manifest for this release"
    )
else:
    print(
        f"ok: Cargo.toml is {cargo_version}, plugin manifests are "
        f"{manifest_version}; equality is required once Cargo reaches "
        f"{manifest_version}"
    )
PY
