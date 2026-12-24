/* One bounded SPSC ring per (producer, consumer) pair, and an immutable pattern
 * trie that producers read under a hazard pointer. Subscription changes only
 * edit a list; the next publish rebuilds the trie from it. */
#include "router.h"

#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>

#define LINE 64
#define N ROUTER_MAX_THREADS

typedef struct {
    char text[ROUTER_MAX_TOPIC + 1];
    uint32_t mask; /* subscribed consumers */
} pattern;

typedef struct {
    const char *rest; /* pattern from its first wildcard on */
    const char *tail; /* literal text after its last wildcard */
    uint32_t tail_len;
    uint32_t mask;
    uint32_t next;
} glob;

typedef struct {
    uint32_t child, sibling; /* 0 = none; node 0 is the root */
    uint32_t exact, prefix;  /* masks for "node" and "node*" */
    uint32_t globs;          /* 1-based index */
    char byte;
} trie_node;

typedef struct index {
    struct index *retired;
    pattern *patterns;
    trie_node *nodes;
    glob *globs;
    uint32_t node_count, glob_count;
} index_t;

typedef struct {
    /* producer side */
    _Alignas(LINE) _Atomic uint64_t tail;
    uint64_t seen_head;
    uint32_t write_slot;
    /* consumer side */
    _Alignas(LINE) _Atomic uint64_t head;
    uint32_t read_slot;
    /* sleeping producer */
    _Alignas(LINE) _Atomic uint32_t waiting;
    _Atomic uint32_t epoch;
    router_event *slots;
} ring;

typedef struct {
    _Alignas(LINE) _Atomic uint32_t sleeping;
    _Atomic uint32_t epoch;
    uint32_t next_ring;
} consumer_state;

typedef struct {
    /* Non-NULL for the whole of a publish, so it also marks the producer active. */
    _Alignas(LINE) _Atomic(index_t *) hazard;
} producer_state;

struct router {
    uint32_t producers, consumers, capacity;
    router_event *slots;
    pthread_mutex_t lock; /* subscription changes only */
    pattern *patterns;
    uint32_t pattern_count, pattern_room;
    index_t *retired;
    _Alignas(LINE) _Atomic(index_t *) index;
    _Atomic uint32_t stale; /* `patterns` is newer than `index` */
    _Atomic uint32_t closed;
    producer_state producer[N];
    consumer_state consumer[N];
    ring rings[N][N]; /* [consumer][producer] */
};

/* ---- pattern index ---- */

static int glob_match(const char *p, const char *t, const char *end) {
    const char *star = NULL, *resume = NULL;
    while (t < end) {
        if (*p == '*') {
            star = ++p;
            resume = t;
            if (!*p) return 1;
        } else if (*p && (*p == '?' || *p == *t)) {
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

static uint32_t index_match(const index_t *ix, const char *topic, size_t len) {
    const char *t = topic, *end = topic + len;
    const trie_node *node = ix->nodes;
    uint32_t mask = 0;
    for (;;) {
        mask |= node->prefix;
        for (uint32_t g = node->globs; g; g = ix->globs[g - 1].next) {
            const glob *gl = &ix->globs[g - 1];
            /* Most candidates end differently, so test that before the full match. */
            if ((gl->mask & ~mask) && gl->tail_len <= (size_t)(end - t) &&
                !memcmp(end - gl->tail_len, gl->tail, gl->tail_len) && glob_match(gl->rest, t, end))
                mask |= gl->mask;
        }
        if (t == end) return mask | node->exact;
        uint32_t child = node->child;
        while (child && ix->nodes[child].byte != *t) child = ix->nodes[child].sibling;
        if (!child) return mask;
        node = &ix->nodes[child];
        t++;
    }
}

static void index_free(index_t *ix) {
    if (!ix) return;
    free(ix->patterns);
    free(ix->nodes);
    free(ix->globs);
    free(ix);
}

static index_t *index_build(const pattern *source, uint32_t count) {
    size_t bytes = 1;
    pattern *patterns = malloc((count + 1) * sizeof *patterns);
    if (count) memcpy(patterns, source, count * sizeof *patterns);
    for (uint32_t i = 0; i < count; i++) bytes += strlen(patterns[i].text);
    index_t *ix = calloc(1, sizeof *ix);
    ix->patterns = patterns;
    ix->nodes = calloc(bytes, sizeof *ix->nodes);
    ix->globs = calloc(count + 1, sizeof *ix->globs);
    ix->node_count = 1;
    for (uint32_t i = 0; i < count; i++) {
        const char *p = patterns[i].text;
        uint32_t at = 0;
        for (; *p && *p != '*' && *p != '?'; p++) {
            uint32_t child = ix->nodes[at].child;
            while (child && ix->nodes[child].byte != *p) child = ix->nodes[child].sibling;
            if (!child) {
                child = ix->node_count++;
                ix->nodes[child].byte = *p;
                ix->nodes[child].sibling = ix->nodes[at].child;
                ix->nodes[at].child = child;
            }
            at = child;
        }
        trie_node *node = &ix->nodes[at];
        if (!*p) {
            node->exact |= patterns[i].mask;
        } else if (p[0] == '*' && !p[1]) {
            node->prefix |= patterns[i].mask;
        } else {
            const char *stop = p + strlen(p), *tail = stop;
            while (tail > p && tail[-1] != '*' && tail[-1] != '?') tail--;
            ix->globs[ix->glob_count++] = (glob){p, tail, stop - tail, patterns[i].mask, node->globs};
            node->globs = ix->glob_count;
        }
    }
    return ix;
}

static void index_refresh(router_t *r) {
    pthread_mutex_lock(&r->lock);
    if (atomic_load(&r->stale)) {
        index_t *old = atomic_exchange(&r->index, index_build(r->patterns, r->pattern_count));
        /* Only now: a publisher that sees `stale` clear must also see the new index. */
        atomic_store(&r->stale, 0);
        old->retired = r->retired;
        r->retired = old;
        for (index_t **at = &r->retired; *at;) {
            index_t *ix = *at;
            int busy = 0;
            for (uint32_t p = 0; p < r->producers; p++) busy |= atomic_load(&r->producer[p].hazard) == ix;
            if (busy) {
                at = &ix->retired;
            } else {
                *at = ix->retired;
                index_free(ix);
            }
        }
    }
    pthread_mutex_unlock(&r->lock);
}

static int change(router_t *r, uint32_t consumer, const char *text, int add) {
    size_t len = strnlen(text, ROUTER_MAX_TOPIC + 1);
    if (consumer >= r->consumers || !len || len > ROUTER_MAX_TOPIC) return ROUTER_EINVAL;
    uint32_t bit = 1u << consumer, at = 0;
    pthread_mutex_lock(&r->lock);
    while (at < r->pattern_count && strcmp(r->patterns[at].text, text)) at++;
    int present = at < r->pattern_count && (r->patterns[at].mask & bit);
    if (present != add) {
        if (at == r->pattern_room) {
            r->pattern_room = r->pattern_room ? 2 * r->pattern_room : 64;
            r->patterns = realloc(r->patterns, r->pattern_room * sizeof *r->patterns);
        }
        if (at == r->pattern_count) {
            memcpy(r->patterns[at].text, text, len + 1);
            r->patterns[at].mask = 0;
            r->pattern_count++;
        }
        r->patterns[at].mask ^= bit;
        if (!r->patterns[at].mask) r->patterns[at] = r->patterns[--r->pattern_count];
        atomic_store(&r->stale, 1);
    }
    pthread_mutex_unlock(&r->lock);
    return add || present ? ROUTER_OK : ROUTER_ENOENT;
}

int router_subscribe(router_t *r, uint32_t consumer, const char *text) {
    return change(r, consumer, text, 1);
}

int router_unsubscribe(router_t *r, uint32_t consumer, const char *text) {
    return change(r, consumer, text, 0);
}

/* ---- lifecycle ---- */

router_t *router_create(uint32_t producers, uint32_t consumers, uint32_t capacity) {
    if (!producers || producers > N || !consumers || consumers > N || !capacity ||
        capacity > ROUTER_MAX_CAPACITY)
        return NULL;
    router_t *r = aligned_alloc(LINE, sizeof *r);
    if (!r) return NULL;
    memset(r, 0, sizeof *r);
    r->slots = calloc((size_t)producers * consumers * capacity, sizeof *r->slots);
    if (!r->slots) {
        free(r);
        return NULL;
    }
    r->producers = producers;
    r->consumers = consumers;
    r->capacity = capacity;
    for (uint32_t c = 0; c < consumers; c++)
        for (uint32_t p = 0; p < producers; p++)
            r->rings[c][p].slots = r->slots + (size_t)(c * producers + p) * capacity;
    pthread_mutex_init(&r->lock, NULL);
    atomic_store(&r->index, index_build(NULL, 0));
    return r;
}

void router_destroy(router_t *r) {
    if (!r) return;
    index_free(atomic_load(&r->index));
    for (index_t *ix = r->retired; ix;) {
        index_t *next = ix->retired;
        index_free(ix);
        ix = next;
    }
    pthread_mutex_destroy(&r->lock);
    free(r->patterns);
    free(r->slots);
    free(r);
}

void router_close(router_t *r) {
    atomic_store(&r->closed, 1);
    for (uint32_t c = 0; c < r->consumers; c++) {
        atomic_fetch_add(&r->consumer[c].epoch, 1);
        platform_wake(&r->consumer[c].epoch, 1);
        for (uint32_t p = 0; p < r->producers; p++) {
            atomic_fetch_add(&r->rings[c][p].epoch, 1);
            platform_wake(&r->rings[c][p].epoch, 1);
        }
    }
}

/* ---- data path ---- */

/* The caller's preceding seq_cst fence pairs with the sleeper's: either we see
 * the flag, or the sleeper sees what we just published. */
static void wake(_Atomic uint32_t *flag, _Atomic uint32_t *epoch) {
    if (atomic_load_explicit(flag, memory_order_relaxed) && atomic_exchange(flag, 0)) {
        atomic_fetch_add(epoch, 1);
        platform_wake(epoch, 1);
    }
}

static void wake_consumers(router_t *r, uint32_t mask) {
    if (!mask) return;
    atomic_thread_fence(memory_order_seq_cst);
    for (; mask; mask &= mask - 1) {
        consumer_state *c = &r->consumer[__builtin_ctz(mask)];
        wake(&c->sleeping, &c->epoch);
    }
}

static int ring_full(router_t *r, ring *q, uint64_t tail) {
    if (tail - q->seen_head < r->capacity) return 0;
    q->seen_head = atomic_load_explicit(&q->head, memory_order_acquire);
    return tail - q->seen_head >= r->capacity;
}

/* Returns 0 if the router closed first. */
static int wait_for_space(router_t *r, ring *q, uint64_t tail) {
    while (ring_full(r, q, tail)) {
        if (atomic_load(&r->closed)) return 0;
        uint32_t epoch = atomic_load(&q->epoch);
        atomic_store(&q->waiting, 1);
        atomic_thread_fence(memory_order_seq_cst);
        if (ring_full(r, q, tail) && !atomic_load(&r->closed)) platform_wait(&q->epoch, epoch);
        atomic_store_explicit(&q->waiting, 0, memory_order_relaxed);
    }
    return 1;
}

int router_publish(router_t *r, uint32_t producer, const char *topic, size_t len,
                   const uint64_t data[2]) {
    if (producer >= r->producers || !len || len > ROUTER_MAX_TOPIC) return ROUTER_EINVAL;
    if (atomic_load(&r->stale)) index_refresh(r);
    _Atomic(index_t *) *hazard = &r->producer[producer].hazard;
    index_t *ix = atomic_load(&r->index), *again;
    for (;; ix = again) {
        atomic_store(hazard, ix);
        again = atomic_load(&r->index);
        if (again == ix) break;
    }
    int result = ROUTER_CLOSED;
    uint32_t pushed = 0;
    if (atomic_load(&r->closed)) goto out;

    for (uint32_t mask = index_match(ix, topic, len); mask; mask &= mask - 1) {
        uint32_t c = __builtin_ctz(mask);
        ring *q = &r->rings[c][producer];
        uint64_t tail = atomic_load_explicit(&q->tail, memory_order_relaxed);
        if (ring_full(r, q, tail)) {
            wake_consumers(r, pushed); /* never sleep on an unannounced event */
            pushed = 0;
            if (!wait_for_space(r, q, tail)) goto out;
        }
        router_event *e = &q->slots[q->write_slot];
        if (++q->write_slot == r->capacity) q->write_slot = 0;
        e->data[0] = data[0];
        e->data[1] = data[1];
        e->producer = producer;
        e->topic_len = len;
        memcpy(e->topic, topic, len);
        e->topic[len] = 0;
        atomic_store_explicit(&q->tail, tail + 1, memory_order_release);
        pushed |= 1u << c;
    }
    result = ROUTER_OK;
out:
    wake_consumers(r, pushed);
    atomic_store_explicit(hazard, NULL, memory_order_release);
    return result;
}

static size_t drain(router_t *r, uint32_t consumer, router_event *out, size_t max) {
    consumer_state *me = &r->consumer[consumer];
    uint32_t touched = 0, p = me->next_ring;
    size_t count = 0;
    for (uint32_t i = 0; i < r->producers && count < max; i++) {
        ring *q = &r->rings[consumer][p];
        uint64_t head = atomic_load_explicit(&q->head, memory_order_relaxed);
        uint64_t ready = atomic_load_explicit(&q->tail, memory_order_acquire) - head;
        if (ready) {
            if (ready > max - count) ready = max - count;
            for (uint64_t k = 0; k < ready; k++) {
                out[count++] = q->slots[q->read_slot];
                if (++q->read_slot == r->capacity) q->read_slot = 0;
            }
            atomic_store_explicit(&q->head, head + ready, memory_order_release);
            touched |= 1u << p;
        }
        if (++p == r->producers) p = 0;
    }
    me->next_ring = p;
    if (touched) {
        atomic_thread_fence(memory_order_seq_cst);
        for (; touched; touched &= touched - 1) {
            ring *q = &r->rings[consumer][__builtin_ctz(touched)];
            wake(&q->waiting, &q->epoch);
        }
    }
    return count;
}

static int has_events(router_t *r, uint32_t consumer) {
    for (uint32_t p = 0; p < r->producers; p++) {
        ring *q = &r->rings[consumer][p];
        if (atomic_load(&q->tail) != atomic_load_explicit(&q->head, memory_order_relaxed)) return 1;
    }
    return 0;
}

size_t router_recv(router_t *r, uint32_t consumer, router_event *out, size_t max) {
    if (consumer >= r->consumers || !max) return 0;
    consumer_state *me = &r->consumer[consumer];
    for (;;) {
        size_t count = drain(r, consumer, out, max);
        if (count) return count;
        if (atomic_load(&r->closed)) {
            /* A publish that beat the close may still be storing. Once every
             * producer is idle, later ones are certain to see `closed`. */
            for (uint32_t p = 0; p < r->producers; p++)
                while (atomic_load(&r->producer[p].hazard)) sched_yield();
            return drain(r, consumer, out, max);
        }
        uint32_t epoch = atomic_load(&me->epoch);
        atomic_store(&me->sleeping, 1);
        atomic_thread_fence(memory_order_seq_cst);
        if (!has_events(r, consumer) && !atomic_load(&r->closed)) platform_wait(&me->epoch, epoch);
        atomic_store_explicit(&me->sleeping, 0, memory_order_relaxed);
    }
}
