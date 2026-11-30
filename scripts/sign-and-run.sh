#!/bin/sh
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at https://mozilla.org/MPL/2.0/.
#
# Cargo runner for aarch64-apple-darwin (see .cargo/config.toml). Signs the
# binary in the first argument with entitlements.plist, then runs all the
# arguments. Hypervisor.framework requires the com.apple.security.hypervisor
# entitlement. Without it, hv_vm_create fails.

set -eu

if [ "$#" -eq 0 ]; then
	echo "usage: $0 <binary> [arguments...]" >&2
	exit 2
fi

repo=$(cd "$(dirname "$0")/.." && pwd)
binary=$1

# Sign a copy, then rename the copy over the binary. A rename is atomic, so
# a run at the same time (for example a second cargo test) never sees a
# partly signed file. The identifier is the name of the binary, not of the
# copy.
copy=$(mktemp "$binary.sign.XXXXXX")
trap 'rm -f "$copy"' EXIT
cp -p "$binary" "$copy"
if ! output=$(codesign --sign - --force --identifier "$(basename "$binary")" \
	--entitlements "$repo/entitlements.plist" "$copy" 2>&1); then
	printf '%s\n' "$output" >&2
	echo "$0: codesign failed for $binary" >&2
	exit 1
fi
mv -f "$copy" "$binary"

exec "$@"
