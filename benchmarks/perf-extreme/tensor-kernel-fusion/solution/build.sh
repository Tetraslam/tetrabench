#!/bin/sh
# The verifier runs this once, from a clean copy of the workspace, before importing
# `fusion`.
set -eu
cd "$(dirname "$0")/fusion"
gcc -std=c11 -O3 -march=native -fno-math-errno -Wall -Wextra -Werror -shared -fPIC \
    kernel.c -o libkernel.so -lm
