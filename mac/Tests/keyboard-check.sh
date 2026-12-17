#!/bin/bash
# Checks that a Windows PC still gets exactly the keys it got before Mac and
# Linux hosts, and that Mac and Linux hosts get theirs
# (mac/Tests/KeyboardCheck/main.swift). Needs only the Swift compiler.
set -euo pipefail
cd "$(dirname "$0")/.."
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
swiftc -O -o "$out/keyboard-check" \
  Glide/Session/KeyboardMapper.swift Glide/Core/HostPlatform.swift \
  Tests/KeyboardCheck/Reference.swift Tests/KeyboardCheck/main.swift
"$out/keyboard-check"
