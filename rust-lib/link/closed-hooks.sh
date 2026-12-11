# [G1035; Fable's chat-module-aws-lc-hooks ruling, H3, H6] closed-hooks.sh NM LIBRARY: fails
# when LIBRARY's dynamic symbol table names any of aws-lc's five allocator hooks (sdallocx,
# OPENSSL_memory_*), undefined or defined. No name is allowed: link/hidden.c closes them on
# every ELF target, and this keeps that state from regressing in silence. NM is an `nm` that
# reads the target's ELF (`nm -D`).
set -euo pipefail
nm=$1
library=$2
dynamic=$("$nm" -D "$library")
if [ -z "$dynamic" ]; then
  echo "closed-hooks: $library has no dynamic symbol table to read" >&2
  exit 1
fi
hooks=$(grep -E ' (sdallocx|OPENSSL_memory_)' <<<"$dynamic" || true)
if [ -n "$hooks" ]; then
  echo "closed-hooks: $library names aws-lc's allocator hooks in its dynamic table:" >&2
  echo "$hooks" >&2
  exit 1
fi
echo "closed-hooks: $library names neither sdallocx nor any OPENSSL_memory_* symbol in its dynamic table"
