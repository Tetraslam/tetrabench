#!/usr/bin/env bash
# Correct but slow: put every pattern at the trie root and test each one in full.
set -euo pipefail
file=${TB_WORKSPACE:-/workspace}/router.c
sed -i -e "s/for (; \*p && \*p != '\*' && \*p != '?'; p++) {/for (; 0; p++) {/" \
    -e "s/while (tail > p && /while (0 \&\& /" "$file"
grep -q 'for (; 0; p++) {' "$file"
grep -q 'while (0 && ' "$file"
