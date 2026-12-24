/* Hidden driver. Checks go line by line over stdout; bench rounds are started
 * by a byte on stdin so the parent can time them with its own clock. */
#define _GNU_SOURCE
#include "router.h"

#include <pthread.h>
#include <sched.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define MAXT ROUTER_MAX_THREADS

static pthread_mutex_t fail_lock = PTHREAD_MUTEX_INITIALIZER;

__attribute__((noreturn, format(printf, 1, 2))) static void fail(const char *format, ...) {
    char text[512];
    va_list args;
    va_start(args, format);
    vsnprintf(text, sizeof text, format, args);
    va_end(args);
    pthread_mutex_lock(&fail_lock); /* never released: the first failure wins */
    printf("FAIL %s\n", text);
    fflush(stdout);
    _exit(1);
}
#define CHECK(ok, ...) do { if (!(ok)) fail(__VA_ARGS__); } while (0)

static uint64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000000ull + t.tv_nsec;
}

static uint64_t cpu_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &t);
    return t.tv_sec * 1000000000ull + t.tv_nsec;
}

static void sleep_ns(uint64_t ns) {
    struct timespec t = {ns / 1000000000, ns % 1000000000};
    nanosleep(&t, NULL);
}

static uint64_t mix(uint64_t x) {
    x += 0x9e3779b97f4a7c15;
    x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9;
    x = (x ^ (x >> 27)) * 0x94d049bb133111eb;
    return x ^ (x >> 31);
}

static uint64_t secret;
typedef struct { uint64_t state; } rng;
static uint64_t next(rng *r) { return mix(r->state += 0x632be59bd9b4e019); }
static uint32_t below(rng *r, uint32_t n) { return next(r) % n; }

/* Payloads are opaque to the router, so it cannot invent or repair an event. */
static void seal(uint32_t producer, uint32_t seq, uint64_t data[2]) {
    data[0] = mix(secret ^ ((uint64_t)producer << 32 | seq));
    data[1] = seq ^ mix(secret + producer + 77);
}

/* Reference semantics: `*` is any run of bytes, `?` is one byte. */
static int ref_match(const char *p, const char *t) {
    const char *star = NULL, *resume = NULL;
    while (*t) {
        if (*p == '*') {
            star = ++p;
            resume = t;
        } else if (*p == '?' || *p == *t) {
            p++;
            t++;
        } else if (star) {
            p = star;
            t = ++resume;
        } else {
            return 0;
        }
    }
    while (*p == '*') p++;
    return !*p;
}

/* ---- traffic: static subscriptions, many threads, exact expectations ---- */

typedef struct { char text[ROUTER_MAX_TOPIC + 1]; } name;
typedef struct { name topic; uint32_t len, mask; } message;

typedef struct {
    uint32_t producers, consumers, capacity, events; /* events per producer */
    uint32_t pattern_count[MAXT];
    name *patterns[MAXT];
    message *messages[MAXT];
    uint32_t *expected[MAXT][MAXT]; /* [consumer][producer] -> seqs */
    uint32_t expected_count[MAXT][MAXT];
    uint64_t deliveries;
} workload;

static void *expect_producer(void *arg) {
    void **pack = arg;
    workload *w = pack[0];
    uint32_t p = (uintptr_t)pack[1];
    for (uint32_t c = 0; c < w->consumers; c++) w->expected[c][p] = malloc(w->events * sizeof(uint32_t));
    for (uint32_t i = 0; i < w->events; i++) {
        message *m = &w->messages[p][i];
        m->len = strlen(m->topic.text);
        m->mask = 0;
        for (uint32_t c = 0; c < w->consumers; c++)
            for (uint32_t s = 0; s < w->pattern_count[c]; s++) {
                const char *text = w->patterns[c][s].text;
                if (*text != '*' && *text != '?' && *text != *m->topic.text) continue; /* cheap reject */
                if (!ref_match(text, m->topic.text)) continue;
                m->mask |= 1u << c;
                w->expected[c][p][w->expected_count[c][p]++] = i;
                break;
            }
    }
    return NULL;
}

static void expect(workload *w) {
    pthread_t threads[MAXT];
    void *packs[MAXT][2];
    for (uint32_t p = 0; p < w->producers; p++) {
        packs[p][0] = w;
        packs[p][1] = (void *)(uintptr_t)p;
        pthread_create(&threads[p], NULL, expect_producer, packs[p]);
    }
    for (uint32_t p = 0; p < w->producers; p++) pthread_join(threads[p], NULL);
    for (uint32_t c = 0; c < w->consumers; c++)
        for (uint32_t p = 0; p < w->producers; p++) w->deliveries += w->expected_count[c][p];
}

static void workload_free(workload *w) {
    for (uint32_t c = 0; c < w->consumers; c++) {
        free(w->patterns[c]);
        for (uint32_t p = 0; p < w->producers; p++) free(w->expected[c][p]);
    }
    for (uint32_t p = 0; p < w->producers; p++) free(w->messages[p]);
    free(w);
}

typedef struct {
    workload *w;
    router_t *r;
    pthread_barrier_t ready;
    _Atomic int go;
    int jitter;            /* random batch sizes and pauses */
    uint32_t burst;        /* >0: paced, this many events per tick */
    uint64_t tick_ns, start, setup_ns;
    uint64_t seed;
    _Atomic uint64_t *sent[MAXT];
    uint64_t *latency[MAXT];
    uint64_t latency_count[MAXT];
    _Atomic int stop_churn;
} traffic;

typedef struct { traffic *t; uint32_t id; } actor;

static void wait_go(traffic *t) {
    pthread_barrier_wait(&t->ready);
    while (!atomic_load(&t->go)) sleep_ns(20000);
}

static void *traffic_produce(void *arg) {
    actor a = *(actor *)arg;
    traffic *t = a.t;
    workload *w = t->w;
    rng random = {mix(t->seed + a.id)};
    char buffer[ROUTER_MAX_TOPIC + 1];
    uint64_t stamp = 0;
    wait_go(t);
    for (uint32_t i = 0; i < w->events; i++) {
        message *m = &w->messages[a.id][i];
        if (t->burst && i % t->burst == 0) {
            /* Behind schedule counts against the router; waking late does not. */
            uint64_t due = t->start + (i / t->burst) * t->tick_ns + a.id * (t->tick_ns / w->producers);
            uint64_t now = now_ns();
            stamp = due;
            if (now < due) {
                sleep_ns(due - now);
                stamp = now_ns();
            }
        }
        if (t->burst) atomic_store_explicit(&t->sent[a.id][i], stamp, memory_order_relaxed);
        if (t->jitter && below(&random, 400) == 0) sleep_ns(below(&random, 100000));
        /* One reused, unterminated buffer: the router has to copy. */
        memcpy(buffer, m->topic.text, m->len);
        buffer[m->len] = 'x';
        uint64_t data[2];
        seal(a.id, i, data);
        int code = router_publish(t->r, a.id, buffer, m->len, data);
        CHECK(code == ROUTER_OK, "publish returned %d while open", code);
    }
    return NULL;
}

static void *traffic_consume(void *arg) {
    actor a = *(actor *)arg;
    traffic *t = a.t;
    workload *w = t->w;
    rng random = {mix(t->seed + 1000 + a.id)};
    uint32_t position[MAXT] = {0};
    router_event batch[129];
    wait_go(t);
    for (;;) {
        size_t max = t->jitter ? 1 + below(&random, below(&random, 2) ? 4 : 128) : 128;
        batch[max].producer = 0xabcdef;
        size_t n = router_recv(t->r, a.id, batch, max);
        uint64_t now = t->burst ? now_ns() : 0;
        CHECK(n <= max && batch[max].producer == 0xabcdef, "recv overran its buffer");
        if (!n) break;
        for (size_t i = 0; i < n; i++) {
            router_event *e = &batch[i];
            uint32_t p = e->producer;
            CHECK(p < w->producers, "recv returned producer %u", p);
            CHECK(position[p] < w->expected_count[a.id][p], "consumer %u got an extra event", a.id);
            uint32_t seq = w->expected[a.id][p][position[p]++];
            message *m = &w->messages[p][seq];
            uint64_t data[2];
            seal(p, seq, data);
            CHECK(e->data[0] == data[0] && e->data[1] == data[1],
                  "consumer %u: event from producer %u dropped, reordered, duplicated or misrouted", a.id, p);
            CHECK(e->topic_len == m->len && !memcmp(e->topic, m->topic.text, m->len + 1), "topic corrupted");
            if (t->burst) {
                uint64_t sent = atomic_load_explicit(&t->sent[p][seq], memory_order_relaxed);
                t->latency[a.id][t->latency_count[a.id]++] = now > sent ? now - sent : 0;
            }
        }
        if (t->jitter && below(&random, 50) == 0) sleep_ns(below(&random, 200000));
    }
    for (uint32_t p = 0; p < w->producers; p++)
        CHECK(position[p] == w->expected_count[a.id][p], "consumer %u lost %u events from producer %u",
              a.id, w->expected_count[a.id][p] - position[p], p);
    CHECK(router_recv(t->r, a.id, batch, 1) == 0, "recv returned events after end of stream");
    return NULL;
}

/* Subscription changes that no topic can match must not disturb delivery. */
static void *traffic_churn(void *arg) {
    traffic *t = arg;
    rng random = {mix(t->seed + 5000)};
    while (!atomic_load(&t->stop_churn)) {
        uint32_t c = below(&random, t->w->consumers);
        char text[32];
        snprintf(text, sizeof text, "%s#%u*", below(&random, 2) ? "*" : "", below(&random, 50));
        CHECK(router_subscribe(t->r, c, text) == ROUTER_OK, "subscribe failed under load");
        if (below(&random, 4)) CHECK(router_unsubscribe(t->r, c, text) == ROUTER_OK, "unsubscribe failed under load");
        sleep_ns(20000);
    }
    return NULL;
}

/* Returns nanoseconds from release to the last consumer finishing. */
static uint64_t run_traffic(workload *w, traffic *t, int churn, int announce) {
    pthread_t producers[MAXT], consumers[MAXT], churner;
    actor pa[MAXT], ca[MAXT];
    t->w = w;
    t->r = router_create(w->producers, w->consumers, w->capacity);
    CHECK(t->r, "router_create failed");
    uint64_t setup = now_ns();
    for (uint32_t c = 0; c < w->consumers; c++)
        for (uint32_t s = 0; s < w->pattern_count[c]; s++)
            CHECK(router_subscribe(t->r, c, w->patterns[c][s].text) == ROUTER_OK, "subscribe failed");
    /* No bench pattern matches this, but it forces any deferred index work. */
    CHECK(!announce || router_publish(t->r, 0, "!", 1, (uint64_t[2]){0}) == ROUTER_OK, "publish failed");
    t->setup_ns = now_ns() - setup;
    pthread_barrier_init(&t->ready, NULL, w->producers + w->consumers + 1);
    for (uint32_t i = 0; i < w->consumers; i++) {
        ca[i] = (actor){t, i};
        pthread_create(&consumers[i], NULL, traffic_consume, &ca[i]);
    }
    for (uint32_t i = 0; i < w->producers; i++) {
        pa[i] = (actor){t, i};
        pthread_create(&producers[i], NULL, traffic_produce, &pa[i]);
    }
    pthread_barrier_wait(&t->ready);
    if (churn) pthread_create(&churner, NULL, traffic_churn, t);
    if (announce) {
        puts("START");
        fflush(stdout);
    }
    uint64_t start = now_ns();
    t->start = start + 1000000;
    atomic_store(&t->go, 1);
    for (uint32_t i = 0; i < w->producers; i++) pthread_join(producers[i], NULL);
    if (churn) {
        atomic_store(&t->stop_churn, 1);
        pthread_join(churner, NULL);
    }
    router_close(t->r);
    for (uint32_t i = 0; i < w->consumers; i++) pthread_join(consumers[i], NULL);
    uint64_t elapsed = now_ns() - start;
    if (announce) {
        puts("STOP");
        fflush(stdout);
    }
    router_destroy(t->r);
    pthread_barrier_destroy(&t->ready);
    return elapsed;
}

/* ---- bench ---- */

static const char *const DOMAINS[] = {"printer", "post", "nerv", "inbox", "build", "train", "camera", "deploy",
                                      "proxy", "pager", "node", "nvme", "bench", "backup", "calendar", "chat"};
static const char *const ACTIONS[] = {"done", "fail", "fill", "urgent", "layer", "start", "stop", "retry"};

static workload *bench_workload(void) {
    rng random = {mix(secret ^ 1)};
    workload *w = calloc(1, sizeof *w);
    *w = (workload){.producers = 8, .consumers = 8, .capacity = 256, .events = 12500};
    uint32_t salt = below(&random, 9000);
    for (uint32_t c = 0; c < 8; c++) {
        w->pattern_count[c] = 384;
        w->patterns[c] = calloc(384, sizeof(name));
        for (uint32_t s = 0; s < 384; s++) {
            const char *d = DOMAINS[below(&random, 16)], *a = ACTIONS[below(&random, 8)];
            uint32_t unit = salt + below(&random, 64);
            char *text = w->patterns[c][s].text;
            if (s < 280) snprintf(text, 64, "%s.unit%04u.%s", d, unit, a);
            else if (s < 366) snprintf(text, 64, "%s.unit%04u.*", d, unit);
            else if (s < 373) snprintf(text, 64, "%s.*%u.%s", d, unit % 100, a);
            else if (s < 377) snprintf(text, 64, "%s.job-%x*.%s", d, below(&random, 16), a);
            else if (s < 382) snprintf(text, 64, "%s.unit%03u?.%s", d, unit / 10, a);
            else snprintf(text, 64, "*.unit%04u.%s", unit, a);
        }
    }
    for (uint32_t p = 0; p < 8; p++) {
        w->messages[p] = calloc(w->events, sizeof(message));
        for (uint32_t i = 0; i < w->events; i++) {
            const char *d = DOMAINS[below(&random, 16)], *a = ACTIONS[below(&random, 8)];
            char *text = w->messages[p][i].topic.text;
            if (below(&random, 4) == 0) /* one-off topics, so caching alone is not enough */
                snprintf(text, 64, "%s.job-%012llx.%s", d, (unsigned long long)(next(&random) >> 16), a);
            else
                snprintf(text, 64, "%s.unit%04u.%s", d, salt + below(&random, 64), a);
        }
    }
    expect(w);
    return w;
}

static int by_value(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return (x > y) - (x < y);
}

static void bench(void) {
    workload *w = bench_workload();
    printf("READY %llu\n", (unsigned long long)w->deliveries);
    fflush(stdout);
    for (int command; (command = getchar()) != EOF;) {
        /* Share the expensive expected trace, never a previous router's caches. */
        pid_t child = fork();
        CHECK(child >= 0, "cannot fork benchmark");
        if (child) {
            int status;
            CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status),
                  "benchmark process failed");
            continue;
        }
        traffic t = {.seed = secret};
        if (command == 'T') {
            uint64_t ns = run_traffic(w, &t, 0, 1);
            printf("RESULT %.9f %.3f\n", ns * 1e-9, t.setup_ns / 1e6);
        } else if (command == 'L') {
            /* 100k events over 1.25 s: 8 producers, 10 events each per millisecond. */
            t.burst = 10;
            t.tick_ns = 1000000;
            for (uint32_t i = 0; i < 8; i++) {
                t.sent[i] = calloc(w->events, sizeof(uint64_t));
                uint64_t count = 0;
                for (uint32_t p = 0; p < 8; p++) count += w->expected_count[i][p];
                t.latency[i] = calloc(count + 1, sizeof(uint64_t));
            }
            run_traffic(w, &t, 0, 1);
            uint64_t *all = malloc(w->deliveries * sizeof *all), count = 0;
            for (uint32_t i = 0; i < 8; i++) {
                memcpy(all + count, t.latency[i], t.latency_count[i] * sizeof *all);
                count += t.latency_count[i];
                free(t.latency[i]);
                free(t.sent[i]);
            }
            qsort(all, count, sizeof *all, by_value);
            printf("RESULT %.3f %.3f\n", all[count / 2] / 1e3, all[count * 99 / 100] / 1e3);
            free(all);
        }
        fflush(stdout);
        _exit(0);
    }
    workload_free(w);
}

/* ---- correctness checks ---- */

static void random_text(rng *r, char *out, const char *alphabet, uint32_t max) {
    uint32_t len = 1 + below(r, max), n = strlen(alphabet);
    for (uint32_t i = 0; i < len; i++) out[i] = alphabet[below(r, n)];
    out[len] = 0;
}

/* One thread, so every outcome is determined: matching, live subscription
 * changes, dedup, per-producer order, and nothing extra at the end. */
static void check_matching(void) {
    enum { P = 3, C = 5, CAP = 700, POOL = 24 };
    rng random = {mix(secret ^ 2)};
    for (int round = 0; round < 60; round++) {
        router_t *r = router_create(P, C, CAP);
        CHECK(r, "router_create failed");
        const char *topics = round % 3 ? "ab." : "abcdefgh.-_[]\\";
        const char *globs = round % 3 ? "aabb..*?" : "abcdefgh.-_[]\\**??";
        uint32_t longest = round % 5 == 0 ? ROUTER_MAX_TOPIC : 7;
        name pool[POOL];
        char active[C][POOL] = {{0}};
        for (int i = 0; i < POOL; i++) random_text(&random, pool[i].text, globs, longest);
        strcpy(pool[0].text, "*");
        strcpy(pool[1].text, "a*");
        strcpy(pool[2].text, "a");
        static name sent[P][C][CAP];
        static uint64_t data[P][C][CAP][2];
        uint32_t head[P][C] = {{0}}, tail[P][C] = {{0}}, seq = 0;
        router_event batch[64];
        int steps = 600;
        for (int step = 0; step <= steps; step++) {
            uint32_t c = below(&random, C), kind = step == steps ? 99 : below(&random, 10);
            if (kind < 2) {
                uint32_t s = below(&random, POOL);
                int on = below(&random, 5) < 2, known = 0;
                for (int k = 0; k < POOL; k++) known |= active[c][k] && !strcmp(pool[k].text, pool[s].text);
                char text[ROUTER_MAX_TOPIC + 1];
                strcpy(text, pool[s].text);
                int code = on ? router_subscribe(r, c, text) : router_unsubscribe(r, c, text);
                memset(text, '*', sizeof text - 1); /* the pattern must have been copied */
                CHECK(code == (on || known ? ROUTER_OK : ROUTER_ENOENT), "%s returned %d",
                      on ? "subscribe" : "unsubscribe", code);
                for (int k = 0; k < POOL; k++)
                    if (!strcmp(pool[k].text, pool[s].text)) active[c][k] = on;
            } else if (kind < 9) {
                uint32_t p = below(&random, P);
                name topic;
                /* Often repeat a topic, so a stale match cache is noticed. */
                rng repeat = {mix(secret + round * 1000 + below(&random, 12))};
                random_text(below(&random, 3) ? &repeat : &random, topic.text, topics, longest);
                uint64_t d[2];
                seal(p, seq++, d);
                int code = router_publish(r, p, topic.text, strlen(topic.text), d);
                CHECK(code == ROUTER_OK, "publish returned %d", code);
                for (uint32_t k = 0; k < C; k++) {
                    int hit = 0;
                    for (int s = 0; s < POOL && !hit; s++) hit = active[k][s] && ref_match(pool[s].text, topic.text);
                    if (!hit) continue;
                    sent[p][k][tail[p][k]] = topic;
                    memcpy(data[p][k][tail[p][k]++], d, sizeof d);
                }
            }
            if (kind == 99) router_close(r);
            for (uint32_t k = kind == 99 ? 0 : c; k < (kind == 99 ? C : kind == 9 ? c + 1 : c); k++)
                for (;;) {
                    uint32_t waiting = 0;
                    for (int p = 0; p < P; p++) waiting += tail[p][k] - head[p][k];
                    if (kind == 9 && !waiting) break;
                    size_t max = 1 + below(&random, 64), n = router_recv(r, k, batch, max);
                    CHECK(n <= max && (n > 0) == (waiting > 0),
                          "recv returned %zu with %u events pending", n, waiting);
                    if (!n) break;
                    for (size_t i = 0; i < n; i++) {
                        uint32_t p = batch[i].producer;
                        CHECK(p < P && head[p][k] < tail[p][k], "event delivered to a consumer that should not get it");
                        uint32_t at = head[p][k]++;
                        CHECK(!memcmp(batch[i].data, data[p][k][at], 16), "wrong event or order after subscription changes");
                        CHECK(batch[i].topic_len == strlen(sent[p][k][at].text) && !strcmp(batch[i].topic, sent[p][k][at].text),
                              "topic corrupted");
                    }
                    if (kind == 9) break;
                }
        }
        uint64_t d[2] = {0};
        CHECK(router_publish(r, 0, "a", 1, d) == ROUTER_CLOSED, "publish after close must return ROUTER_CLOSED");
        router_destroy(r);
    }
    CHECK(!router_create(0, 1, 1) && !router_create(1, 17, 1) && !router_create(1, 1, 4097), "router_create accepted bad limits");
    router_t *r = router_create(1, 1, 1);
    char big[65];
    memset(big, 'a', 64);
    big[64] = 0;
    uint64_t d[2] = {0};
    CHECK(router_subscribe(r, 1, "a") == ROUTER_EINVAL && router_subscribe(r, 0, "") == ROUTER_EINVAL &&
              router_subscribe(r, 0, big) == ROUTER_EINVAL && router_unsubscribe(r, 1, "a") == ROUTER_EINVAL &&
              router_publish(r, 1, "a", 1, d) == ROUTER_EINVAL && router_publish(r, 0, "a", 0, d) == ROUTER_EINVAL &&
              router_publish(r, 0, big, 64, d) == ROUTER_EINVAL,
          "invalid arguments must return ROUTER_EINVAL");
    router_destroy(r);
}

typedef struct {
    router_t *r;
    uint32_t producer, count;
    const char *topic;
    _Atomic uint32_t accepted;
    _Atomic int code;
} publisher;

static void *publish_many(void *arg) {
    publisher *p = arg;
    for (uint32_t i = 0; i < p->count; i++) {
        uint64_t data[2];
        seal(p->producer, i, data);
        int code = router_publish(p->r, p->producer, p->topic, strlen(p->topic), data);
        if (code) {
            atomic_store(&p->code, code);
            break;
        }
        atomic_fetch_add(&p->accepted, 1);
    }
    return NULL;
}

static void reaches(publisher *p, uint32_t want) {
    uint64_t deadline = now_ns() + 3000000000ull;
    while (atomic_load(&p->accepted) < want) {
        CHECK(now_ns() < deadline, "publisher stuck at %u accepted events, expected %u", atomic_load(&p->accepted), want);
        sleep_ns(50000);
    }
}

/* The limit is exact and per (producer, consumer) pair. */
static void check_backpressure(void) {
    static const uint32_t capacities[] = {1, 2, 3, 7, 100, 1000};
    for (size_t k = 0; k < sizeof capacities / sizeof *capacities; k++) {
        uint32_t cap = capacities[k], received = 0;
        router_t *r = router_create(2, 2, cap);
        router_subscribe(r, 0, "slow.*");
        router_subscribe(r, 1, "fast.*");
        publisher a = {.r = r, .producer = 0, .count = cap + 50, .topic = "slow.a"};
        publisher b = {.r = r, .producer = 1, .count = cap, .topic = "slow.b"};
        publisher f = {.r = r, .producer = 1, .count = cap, .topic = "fast.b"};
        pthread_t ta, tb;
        pthread_create(&ta, NULL, publish_many, &a);
        reaches(&a, cap);
        sleep_ns(15000000);
        CHECK(atomic_load(&a.accepted) == cap, "capacity %u but %u events were accepted", cap, atomic_load(&a.accepted));
        /* A blocked producer holds up neither other producers nor other consumers. */
        pthread_create(&tb, NULL, publish_many, &b);
        reaches(&b, cap);
        pthread_join(tb, NULL);
        pthread_create(&tb, NULL, publish_many, &f);
        reaches(&f, cap);
        pthread_join(tb, NULL);
        router_event e;
        uint32_t from[2] = {0};
        for (int i = 0; i < 40 && received < 2 * cap; i++) {
            CHECK(router_recv(r, 0, &e, 1) == 1, "recv returned nothing with events pending");
            uint64_t data[2];
            seal(e.producer, from[e.producer]++, data);
            CHECK(e.data[0] == data[0], "wrong event under backpressure");
            received++;
            reaches(&a, cap + (from[0] < 50 ? from[0] : 50));
        }
        uint32_t accepted = atomic_load(&a.accepted);
        router_close(r);
        pthread_join(ta, NULL);
        CHECK(accepted == a.count || a.code == ROUTER_CLOSED, "close did not release a blocked publisher");
        while (router_recv(r, 0, &e, 1)) {
            uint64_t data[2];
            seal(e.producer, from[e.producer]++, data);
            CHECK(e.data[0] == data[0], "wrong event while draining");
        }
        CHECK(from[1] == cap && from[0] >= a.accepted && from[0] <= a.accepted + 1,
              "accepted %u events before close, delivered %u", a.accepted, from[0]);
        for (uint32_t i = 0; i < cap; i++) CHECK(router_recv(r, 1, &e, 1) == 1, "event lost after close");
        CHECK(router_recv(r, 1, &e, 1) == 0, "extra event after close");
        router_destroy(r);
    }
}

static void check_stress(void) {
    /* A completed subscription change must be visible to every publisher,
     * including those racing to rebuild a lazy index. Drain only after close. */
    router_t *live = router_create(8, 1, 64);
    CHECK(live, "router_create failed");
    for (int round = 0; round < 32; round++) {
        int rc = round % 2 ? router_unsubscribe(live, 0, "live.*")
                           : router_subscribe(live, 0, "live.*");
        CHECK(rc == ROUTER_OK, "subscription change failed");
        pthread_t threads[8];
        publisher p[8];
        for (int i = 0; i < 8; i++) {
            p[i] = (publisher){.r = live, .producer = i, .count = 1,
                               .topic = round % 2 ? "live.off" : "live.on"};
            CHECK(!pthread_create(&threads[i], NULL, publish_many, &p[i]), "publisher failed");
        }
        for (int i = 0; i < 8; i++) {
            pthread_join(threads[i], NULL);
            CHECK(p[i].accepted == 1, "publish failed");
        }
    }
    router_close(live);
    router_event event;
    int seen[8] = {0};
    while (router_recv(live, 0, &event, 1)) {
        CHECK(event.producer < 8 && !strcmp(event.topic, "live.on"), "stale subscription");
        seen[event.producer]++;
    }
    for (int i = 0; i < 8; i++) CHECK(seen[i] == 16, "missed subscription update");
    router_destroy(live);
    rng random = {mix(secret ^ 3)};
    for (int round = 0; round < 14; round++) {
        workload *w = calloc(1, sizeof *w);
        w->producers = round < 4 ? 8 : 1 + below(&random, 8);
        w->consumers = round < 4 ? 8 : 1 + below(&random, 8);
        w->capacity = round % 2 ? 1 + below(&random, 40) : 1 + below(&random, 3);
        w->events = 1200;
        for (uint32_t c = 0; c < w->consumers; c++) {
            w->pattern_count[c] = 1 + below(&random, 4);
            w->patterns[c] = calloc(w->pattern_count[c], sizeof(name));
            for (uint32_t s = 0; s < w->pattern_count[c]; s++)
                random_text(&random, w->patterns[c][s].text, "aabbc..*?", 6);
        }
        for (uint32_t p = 0; p < w->producers; p++) {
            w->messages[p] = calloc(w->events, sizeof(message));
            for (uint32_t i = 0; i < w->events; i++) random_text(&random, w->messages[p][i].topic.text, "abc.", 5);
        }
        expect(w);
        traffic t = {.seed = next(&random), .jitter = round % 3 != 0};
        run_traffic(w, &t, 1, 0);
        workload_free(w);
    }
}

typedef struct { router_t *r; uint32_t got[4]; } collector;

static void *collect(void *arg) {
    collector *c = arg;
    router_event batch[8];
    size_t n;
    while ((n = router_recv(c->r, 0, batch, 8)))
        for (size_t i = 0; i < n; i++) {
            uint64_t data[2];
            uint32_t p = batch[i].producer;
            CHECK(p < 4, "bad producer");
            seal(p, c->got[p]++, data);
            CHECK(batch[i].data[0] == data[0], "event dropped or reordered around close");
        }
    return NULL;
}

/* An accepted publish is delivered even when it races with close. */
static void check_close(void) {
    rng random = {mix(secret ^ 4)};
    for (int round = 0; round < 200; round++) {
        router_t *r = router_create(4, 1, 1 + below(&random, 64));
        router_subscribe(r, 0, "x*");
        publisher p[4];
        pthread_t threads[4], reader;
        collector c = {.r = r};
        pthread_create(&reader, NULL, collect, &c);
        for (uint32_t i = 0; i < 4; i++) {
            p[i] = (publisher){.r = r, .producer = i, .count = 100000000, .topic = "x.y"};
            pthread_create(&threads[i], NULL, publish_many, &p[i]);
        }
        uint64_t until = now_ns() + below(&random, 300000);
        while (now_ns() < until) sched_yield();
        router_close(r);
        for (int i = 0; i < 4; i++) pthread_join(threads[i], NULL);
        pthread_join(reader, NULL);
        for (int i = 0; i < 4; i++) {
            CHECK(p[i].code == ROUTER_CLOSED, "publish returned %d after close", p[i].code);
            CHECK(c.got[i] == p[i].accepted || c.got[i] == p[i].accepted + 1,
                  "accepted %u events before close, delivered %u", p[i].accepted, c.got[i]);
        }
        router_destroy(r);
    }
}

static long rss_kb(void) {
    long pages = 0, ignored;
    FILE *f = fopen("/proc/self/statm", "r");
    if (!f || fscanf(f, "%ld %ld", &ignored, &pages) != 2) fail("cannot read /proc/self/statm");
    fclose(f);
    return pages * (sysconf(_SC_PAGESIZE) / 1024);
}

/* Unlimited distinct topics and endless subscription changes need bounded memory. */
static void check_memory(void) {
    router_t *r = router_create(1, 1, 64);
    router_subscribe(r, 0, "keep.*");
    rng random = {mix(secret ^ 5)};
    router_event e;
    long before = 0;
    for (uint32_t i = 0; i < 600000; i++) {
        if (i == 20000) before = rss_kb();
        char topic[64];
        static const char hex[] = "0123456789abcdef";
        memcpy(topic, i % 64 ? "drop." : "keep.", 5);
        for (int k = 0; k < 4; k++) {
            uint64_t bits = next(&random);
            for (int j = 0; j < 14; j++, bits >>= 4) topic[5 + k * 14 + j] = hex[bits & 15];
        }
        uint64_t data[2];
        seal(0, i, data);
        CHECK(router_publish(r, 0, topic, 61, data) == ROUTER_OK, "publish failed");
        if (i % 64 == 0) CHECK(router_recv(r, 0, &e, 1) == 1 && e.data[0] == data[0], "wrong event");
        if (i % 8 == 0) {
            char text[32];
            snprintf(text, sizeof text, "churn%u.*", i);
            router_subscribe(r, 0, text);
            router_unsubscribe(r, 0, text);
        }
    }
    printf("METRIC rss_growth_mb %.3f\n", (rss_kb() - before) / 1024.0);
    router_destroy(r);
}

static void *recv_once(void *arg) {
    actor *a = arg;
    router_event e;
    return (void *)(uintptr_t)router_recv((router_t *)a->t, a->id, &e, 1);
}

/* Waiting threads sleep, and still wake for the next event. */
static void check_idle(void) {
    router_t *r = router_create(4, 8, 4);
    pthread_t readers[7], writers[4];
    actor actors[7];
    publisher p[4];
    for (uint32_t c = 0; c < 8; c++) router_subscribe(r, c, c == 7 ? "full" : "wake");
    for (uint32_t c = 0; c < 7; c++) {
        actors[c] = (actor){(traffic *)r, c};
        pthread_create(&readers[c], NULL, recv_once, &actors[c]);
    }
    for (uint32_t i = 0; i < 4; i++) {
        p[i] = (publisher){.r = r, .producer = i, .count = 5, .topic = "full"};
        pthread_create(&writers[i], NULL, publish_many, &p[i]);
        reaches(&p[i], 4);
    }
    sleep_ns(100000000);
    uint64_t cpu = cpu_ns(), wall = now_ns();
    sleep_ns(500000000);
    printf("METRIC idle_cpu_pct %.3f\n", 100.0 * (cpu_ns() - cpu) / (now_ns() - wall));
    router_event batch[20];
    for (size_t got = 0; got < 20;) got += router_recv(r, 7, batch, 20 - got);
    for (int i = 0; i < 4; i++) pthread_join(writers[i], NULL);
    uint64_t data[2] = {1, 2};
    CHECK(router_publish(r, 0, "wake", 4, data) == ROUTER_OK, "publish failed");
    for (int c = 0; c < 7; c++) {
        void *n;
        pthread_join(readers[c], &n);
        CHECK(n == (void *)1, "sleeping consumer did not receive the event");
    }
    router_close(r);
    router_destroy(r);
}

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    secret = strtoull(argv[2], NULL, 16);
    const struct { const char *name; void (*run)(void); } modes[] = {
        {"bench", bench},   {"matching", check_matching}, {"backpressure", check_backpressure},
        {"stress", check_stress}, {"close", check_close}, {"memory", check_memory}, {"idle", check_idle},
    };
    for (size_t i = 0; i < sizeof modes / sizeof *modes; i++)
        if (!strcmp(argv[1], modes[i].name)) {
            modes[i].run();
            puts("OK");
            return 0;
        }
    return 2;
}
