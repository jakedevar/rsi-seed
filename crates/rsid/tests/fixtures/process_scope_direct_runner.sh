#!/bin/sh
# #8822: SystemdRunCompat::detect runs --version, which has no -- for the loop below to stop at.
[ "${1:-}" != --version ] || { echo "systemd 257 (fixture)"; exit 0; }
while [ "$1" != -- ]; do shift; done
shift
exec "$@"
