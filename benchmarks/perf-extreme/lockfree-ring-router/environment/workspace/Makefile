CFLAGS ?= -std=gnu17 -O2 -g -Wall -Wextra -pthread

bench: bench.c router.c platform.c router.h
	$(CC) $(CFLAGS) bench.c router.c platform.c -o $@

run: bench
	./bench

clean:
	rm -f bench

.PHONY: run clean
