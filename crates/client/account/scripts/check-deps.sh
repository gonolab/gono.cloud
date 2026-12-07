#!/bin/sh
# What a product without iroh takes in with gono-account (default features off): no iroh, no
# gono-connect, no cryptography but ring (no aws-lc-rs, OpenSSL or the dalek crates), no
# webpki-roots, and only the licences of Input Show's allow list (its core/deny.toml). The tree
# covers the systems products ship on, not only this machine's, since the platform verifier takes
# in different crates on each. `openssl-probe` is allowed: rustls-native-certs uses it on Linux
# to find the system's certificate files, and it neither links nor contains OpenSSL.
#
# Usage: crates/client/account/scripts/check-deps.sh   (from the repository root; needs python3)
set -eu

targets="x86_64-unknown-linux-gnu aarch64-apple-darwin x86_64-pc-windows-msvc
    aarch64-unknown-linux-ohos aarch64-linux-android aarch64-apple-ios"
target_args=$(for target in $targets; do printf -- '--target %s ' "$target"; done)
# shellcheck disable=SC2086 # one word per argument
tree=$(cargo tree -p gono-account --no-default-features -e normal,build --prefix none --locked \
    $target_args)
names=$(printf '%s\n' "$tree" | sed 's/ .*//' | sort -u)

banned=$(printf '%s\n' "$names" | grep -E '^(iroh.*|gono-connect|aws-lc.*|openssl|openssl-sys|openssl-src|openssl-macros|native-tls|ed25519-dalek|curve25519-dalek|webpki-roots)$' || true)
if [ -n "$banned" ]; then
    echo "gono-account must not depend on:" >&2
    printf '  %s\n' "$banned" >&2
    exit 1
fi

cargo metadata --format-version 1 --locked |
    python3 -c '
import json, re, sys

ALLOW = {
    "MIT", "MIT-0", "Apache-2.0", "Apache-2.0 WITH LLVM-exception", "BSD-2-Clause",
    "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0", "Unicode-DFS-2016",
}

def allowed(expression):
    """Whether an SPDX expression can be met with allowed licences (AND binds tighter)."""
    tokens = re.findall(r"\(|\)|[^\s()]+(?:\s+WITH\s+[^\s()]+)?", expression.replace("/", " OR "))
    position = 0

    def either():
        nonlocal position
        result = both()
        while position < len(tokens) and tokens[position] == "OR":
            position += 1
            result = both() or result
        return result

    def both():
        nonlocal position
        result = atom()
        while position < len(tokens) and tokens[position] == "AND":
            position += 1
            result = atom() and result
        return result

    def atom():
        nonlocal position
        token = tokens[position]
        position += 1
        if token == "(":
            result = either()
            position += 1
            return result
        return re.sub(r"\s+", " ", token) in ALLOW

    return either()

metadata = json.load(sys.stdin)
wanted = {tuple(line.split()) for line in sys.argv[1].splitlines() if line.strip()}
failed = False
for package in metadata["packages"]:
    if (package["name"], "v" + package["version"]) not in wanted:
        continue
    licence = package.get("license")
    if not licence or not allowed(licence):
        name, version = package["name"], package["version"]
        print(f"licence not allowed: {name} {version}: {licence}", file=sys.stderr)
        failed = True
sys.exit(1 if failed else 0)
' "$(printf '%s\n' "$tree" | sed 's/ (.*//' | sort -u)"

echo "gono-account: $(printf '%s\n' "$names" | wc -l | tr -d ' ') crates, no iroh, ring only, licences allowed"
