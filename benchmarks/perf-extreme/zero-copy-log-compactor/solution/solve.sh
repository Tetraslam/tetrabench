#!/usr/bin/env bash
# Oracle: a chunked, in-place parser feeding sorted per-metric columns.
set -euo pipefail
cd "${TB_WORKSPACE:-/workspace}"

cat > compact.c <<'C'
#define _GNU_SOURCE
#include <fcntl.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define CHUNK (1u << 18)

/* One metric's surviving points, always sorted by step. */
typedef struct {
    char *name;
    size_t name_len, count, cap;
    uint32_t *steps;
    double *values;
} Series;

typedef struct {
    const char *name;
    size_t name_len;
    double value;
} Field;

static Series *series;
static size_t series_count, series_cap;
static Field *fields;
static size_t field_cap;
static uint64_t rows, torn, restarts;

static void die(const char *what) {
    perror(what);
    exit(1);
}

static void *grow(void *old, size_t bytes) {
    void *data = realloc(old, bytes);
    if (!data) die("realloc");
    return data;
}

/* First index whose step is >= step. New rows nearly always land at the tail. */
static size_t lower_bound(const Series *s, uint32_t step) {
    if (!s->count || s->steps[s->count - 1] < step) return s->count;
    size_t low = 0, high = s->count - 1;
    while (low < high) {
        size_t middle = (low + high) / 2;
        if (s->steps[middle] < step) low = middle + 1;
        else high = middle;
    }
    return low;
}

static void put(Series *s, uint32_t step, double value) {
    size_t at = lower_bound(s, step);
    if (at < s->count && s->steps[at] == step) {
        s->values[at] = value;
        return;
    }
    if (s->count == s->cap) {
        s->cap = s->cap ? s->cap + s->cap / 2 : 256;
        s->steps = grow(s->steps, s->cap * sizeof *s->steps);
        s->values = grow(s->values, s->cap * sizeof *s->values);
    }
    size_t tail = s->count++ - at;
    if (tail) {
        memmove(s->steps + at + 1, s->steps + at, tail * sizeof *s->steps);
        memmove(s->values + at + 1, s->values + at, tail * sizeof *s->values);
    }
    s->steps[at] = step;
    s->values[at] = value;
}

/* Rows repeat their layout, so the series is usually at the same position. */
static Series *find(const Field *f, size_t hint) {
    if (hint < series_count && series[hint].name_len == f->name_len &&
        !memcmp(series[hint].name, f->name, f->name_len))
        return &series[hint];
    for (size_t i = 0; i < series_count; i++)
        if (series[i].name_len == f->name_len && !memcmp(series[i].name, f->name, f->name_len))
            return &series[i];
    if (series_count == series_cap) {
        series_cap = series_cap ? series_cap * 2 : 16;
        series = grow(series, series_cap * sizeof *series);
    }
    Series *s = &series[series_count++];
    memset(s, 0, sizeof *s);
    s->name = grow(NULL, f->name_len);
    memcpy(s->name, f->name, f->name_len);
    s->name_len = f->name_len;
    return s;
}

static inline const char *skip_space(const char *p) {
    while (*p == ' ' || *p == '\t' || *p == '\r') p++;
    return p;
}

/* p is after the opening quote. Returns the closing quote, or NULL if torn. */
static inline const char *string_end(const char *p, const char *end) {
    for (; p < end; p++) {
        if (*p == '"') return p;
        if (*p == '\\') p++;
    }
    return NULL;
}

static const char *skip_nested(const char *p, const char *end) {
    int depth = 0;
    for (; p < end; p++) {
        if (*p == '"') {
            if (!(p = string_end(p + 1, end))) return NULL;
        } else if (*p == '{' || *p == '[') {
            depth++;
        } else if ((*p == '}' || *p == ']') && !--depth) {
            return p + 1;
        }
    }
    return NULL;
}

/* Exact when both the digits and the power of ten are exact doubles; else strtod. */
static const char *number(const char *p, double *out) {
    static const double tens[] = {1e0,  1e1,  1e2,  1e3,  1e4,  1e5,  1e6,  1e7,
                                  1e8,  1e9,  1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
                                  1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22};
    const char *start = p;
    int negative = *p == '-';
    p += negative;
    uint64_t mantissa = 0;
    int digits = 0, exponent = 0;
    for (; (unsigned)(*p - '0') < 10; p++, digits++) mantissa = mantissa * 10 + (*p - '0');
    if (*p == '.')
        for (p++; (unsigned)(*p - '0') < 10; p++, digits++, exponent--)
            mantissa = mantissa * 10 + (*p - '0');
    if (*p == 'e' || *p == 'E') {
        int sign = 1, power = 0;
        p++;
        if (*p == '-' || *p == '+') sign = *p++ == '-' ? -1 : 1;
        for (; (unsigned)(*p - '0') < 10; p++)
            if (power < 10000) power = power * 10 + (*p - '0');
        exponent += sign * power;
    }
    if (digits > 18 || mantissa > (1ull << 53) || exponent < -22 || exponent > 22) {
        *out = strtod(start, NULL);
        return p;
    }
    double value = (double)mantissa;
    value = exponent < 0 ? value / tens[-exponent] : value * tens[exponent];
    *out = negative ? -value : value;
    return p;
}

/* The byte at end is a newline, which stops every scan. Nothing is applied until the row closes. */
static void parse_row(const char *line, const char *end) {
    const char *p = skip_space(line);
    if (p == end) return;
    size_t count = 0;
    uint32_t step = 0;
    int has_event = 0, is_restart = 0;
    p = skip_space(p + 1);
    for (;;) {
        if (p >= end || *p != '"') goto torn_row;
        const char *name = p + 1;
        const char *name_end = string_end(name, end);
        if (!name_end) goto torn_row;
        size_t name_len = name_end - name;
        p = skip_space(name_end + 1);
        if (p >= end || *p != ':') goto torn_row;
        p = skip_space(p + 1);
        if (p >= end) goto torn_row;

        int is_event = name_len == 5 && !memcmp(name, "event", 5);
        has_event |= is_event;
        double value;
        if (*p == '"') {
            const char *text = p + 1;
            if (!(p = string_end(text, end))) goto torn_row;
            if (is_event) is_restart = p - text == 7 && !memcmp(text, "restart", 7);
            p++;
            goto next;
        }
        if (*p == '{' || *p == '[') {
            if (!(p = skip_nested(p, end))) goto torn_row;
            goto next;
        }
        if (*p == 't' || *p == 'f' || *p == 'n') {
            while (p < end && *p >= 'a' && *p <= 'z') p++;
            goto next;
        }
        if (*p == 'N') {
            value = NAN;
            p += 3;
        } else if (*p == 'I') {
            value = INFINITY;
            p += 8;
        } else if (*p == '-' && p[1] == 'I') {
            value = -INFINITY;
            p += 9;
        } else {
            p = number(p, &value);
        }
        if (p >= end) goto torn_row;
        if (name_len == 4 && !memcmp(name, "step", 4)) {
            step = (uint32_t)value;
        } else {
            if (count == field_cap) {
                field_cap = field_cap ? field_cap * 2 : 32;
                fields = grow(fields, field_cap * sizeof *fields);
            }
            fields[count++] = (Field){name, name_len, value};
        }
    next:
        p = skip_space(p);
        if (p >= end) goto torn_row;
        if (*p == '}') break;
        p = skip_space(p + 1);
    }

    rows++;
    if (is_restart) {
        restarts++;
        for (size_t i = 0; i < series_count; i++)
            series[i].count = lower_bound(&series[i], step);
    }
    if (has_event) return;
    for (size_t i = 0; i < count; i++) put(find(&fields[i], i), step, fields[i].value);
    return;

torn_row:
    torn++;
}

static void read_rows(const char *path) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) die(path);
    size_t cap = 2 * CHUNK, used = 0;
    char *buffer = grow(NULL, cap + 1);
    for (;;) {
        if (cap - used < CHUNK) {
            cap *= 2;
            buffer = grow(buffer, cap + 1);
        }
        ssize_t got = read(fd, buffer + used, CHUNK);
        if (got < 0) die("read");
        if (!got) break;
        char *line = buffer, *scan = buffer + used, *end = scan + got, *newline;
        while ((newline = memchr(scan, '\n', end - scan))) {
            parse_row(line, newline);
            line = scan = newline + 1;
        }
        used = end - line;
        memmove(buffer, line, used);
    }
    if (used) {
        buffer[used] = '\n';
        parse_row(buffer, buffer + used);
    }
    free(buffer);
    close(fd);
}

static void point(FILE *out, const Series *s, size_t at) {
    fprintf(out, "%s[%u, %.17g]", at ? ", " : "", s->steps[at], s->values[at]);
}

static void lttb(FILE *out, const Series *s, size_t limit) {
    size_t count = s->count;
    if (count <= limit) {
        for (size_t i = 0; i < count; i++) point(out, s, i);
        return;
    }
    double every = (double)(count - 2) / (double)(limit - 2);
    size_t anchor = 0;
    point(out, s, 0);
    for (size_t bucket = 0; bucket < limit - 2; bucket++) {
        size_t start = (size_t)((double)bucket * every) + 1;
        size_t middle = (size_t)((double)(bucket + 1) * every) + 1;
        size_t end = (size_t)((double)(bucket + 2) * every) + 1;
        if (end > count) end = count;
        double mean_x = 0, mean_y = 0;
        for (size_t i = middle; i < end; i++) {
            mean_x += s->steps[i];
            mean_y += s->values[i];
        }
        mean_x /= (double)(end - middle);
        mean_y /= (double)(end - middle);
        double anchor_x = s->steps[anchor], anchor_y = s->values[anchor];
        double best_area = -1;
        size_t best = start;
        for (size_t i = start; i < middle; i++) {
            double area = fabs((anchor_x - mean_x) * (s->values[i] - anchor_y) -
                               (anchor_x - s->steps[i]) * (mean_y - anchor_y));
            if (area > best_area) {
                best_area = area;
                best = i;
            }
        }
        point(out, s, best);
        anchor = best;
    }
    point(out, s, count - 1);
}

static void write_series(FILE *out, Series *s, size_t limit) {
    size_t count = s->count, finite = 0, nans = 0;
    uint32_t last_step = s->steps[count - 1];
    double low = INFINITY, high = -INFINITY;
    for (size_t i = 0; i < count; i++) {
        double value = s->values[i];
        if (!isfinite(value)) {
            nans += isnan(value) != 0;
            continue;
        }
        if (value < low) low = value;
        if (value > high) high = value;
        s->steps[finite] = s->steps[i];
        s->values[finite++] = value;
    }
    fprintf(out, "\"%.*s\": {\"count\": %zu, \"nan\": %zu, \"inf\": %zu, \"last_step\": %u, ",
            (int)s->name_len, s->name, count, nans, count - finite - nans, last_step);
    if (finite) fprintf(out, "\"min\": %.17g, \"max\": %.17g, ", low, high);
    else fputs("\"min\": null, \"max\": null, ", out);
    fputs("\"points\": [", out);
    s->count = finite;
    lttb(out, s, limit);
    fputs("]}", out);
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fputs("usage: compact INPUT OUTPUT [POINTS]\n", stderr);
        return 2;
    }
    size_t limit = argc > 3 ? strtoul(argv[3], NULL, 10) : 1000;
    read_rows(argv[1]);
    FILE *out = fopen(argv[2], "w");
    if (!out) die(argv[2]);
    fprintf(out, "{\"rows\": %lu, \"torn\": %lu, \"restarts\": %lu, \"metrics\": {",
            (unsigned long)rows, (unsigned long)torn, (unsigned long)restarts);
    const char *comma = "";
    for (size_t i = 0; i < series_count; i++) {
        if (!series[i].count) continue;
        fputs(comma, out);
        write_series(out, &series[i], limit);
        comma = ", ";
    }
    fputs("}}\n", out);
    if (fclose(out)) die(argv[2]);
    return 0;
}
C

cat > build.sh <<'B'
#!/bin/sh
set -e
# Contraction would change LTTB's rounding on targets with fused multiply-add.
gcc -O2 -std=gnu11 -Wall -Wextra -ffp-contract=off -o compact.tmp compact.c -lm
mv -f compact.tmp compact
B
chmod +x build.sh
./build.sh
