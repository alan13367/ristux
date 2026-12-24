#!/bin/sh
# Stands in for the C compiler when programs for Ristux are built.
echo "this package wants to compile C, which Ristux does not have: $*" >&2
exit 1
